// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Call trees that come back to an agent they already passed, and the pending bound. Exercises
//! the `SerialHop` (serial) and `SharedHop` (`serial = false`) agents of the shared
//! `agent_sdk_rust` component, which report a refused call as `err:reentrant-call`.

use crate::Tracing;
use crate::fork::{RemoteStreamingRpc, start_with_remote_streaming_rpc};
use crate::invocation_reads::handle_operation;
use crate::non_serial::await_settled;
use golem_api_grpc::proto::golem::worker::InvocationRejectionReason;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    InvocationHandleOperation, InvocationHandleSuccess, invocation_handle_response,
    invocation_handle_success,
};
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{
    OplogEntry, OplogIndex, OplogPayload, PublicAgentInvocation, PublicOplogEntry,
};
use golem_common::model::{IdempotencyKey, OwnedAgentId, PromiseId};
use golem_common::schema::{FromSchema, IntoSchema, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::invocation_error::InvocationErrorExt;
use golem_test_framework::dsl::{GATE_TIMEOUT, SETTLE_TIMEOUT, TestDsl, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::GolemConfig;
use golem_worker_executor_test_utils::{
    LastUniqueId, ObservedAwaits, PrecompiledComponent, Teardown, TestContext,
    TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies, start,
    start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

const TRIGGER_FN: &str = "golem::rpc::wasm-rpc::trigger";
const PROMISE_WAIT_FN: &str = "golem::api::get_promise_result";

/// One agent on a routed call's path; mirrors the fixture's `Hop`.
#[derive(Clone, IntoSchema)]
struct Hop {
    name: String,
    shared: bool,
    before: Option<PromiseId>,
    after: Option<PromiseId>,
    awaited: bool,
    detach: bool,
}

impl Hop {
    fn to(agent: &HopAgent) -> Self {
        Self {
            name: agent.name.clone(),
            shared: agent.shared,
            before: None,
            after: None,
            awaited: false,
            detach: false,
        }
    }

    fn before(self, release: &PromiseId) -> Self {
        Self {
            before: Some(release.clone()),
            ..self
        }
    }

    fn awaited(self) -> Self {
        Self {
            awaited: true,
            ..self
        }
    }

    fn detached(self) -> Self {
        Self {
            detach: true,
            ..self
        }
    }
}

/// A `SerialHop` or `SharedHop` agent the test started.
struct HopAgent {
    name: String,
    shared: bool,
    key: ParsedAgentKey,
    id: OwnedAgentId,
}

impl HopAgent {
    async fn start(
        executor: &TestWorkerExecutor,
        component: &ComponentDto,
        context: &TestContext,
        name: &str,
        shared: bool,
    ) -> anyhow::Result<Self> {
        let name = format!("{}-{name}", context.redis_prefix());
        let key = if shared {
            agent_key!("SharedHop", name.clone())
        } else {
            agent_key!("SerialHop", name.clone())
        };
        let id = executor.start_agent(&component.id, key.clone()).await?;
        Ok(Self {
            name,
            shared,
            key,
            id,
        })
    }
}

async fn invoke<T: FromSchema>(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &HopAgent,
    method: &str,
    params: TypedSchemaValue,
) -> anyhow::Result<T> {
    executor
        .invoke_and_await_agent(component, &agent.key, method, params)
        .await?
        .into_typed::<T>()
}

/// Routes a call of `amount` from `agent` along `path` and returns its outcome.
async fn route(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &HopAgent,
    path: Vec<Hop>,
    amount: u64,
    after: Option<PromiseId>,
) -> anyhow::Result<String> {
    invoke(
        executor,
        component,
        agent,
        "route",
        data_value!(Option::<PromiseId>::None, path, amount, after),
    )
    .await
}

async fn total(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &HopAgent,
) -> anyhow::Result<u64> {
    invoke(executor, component, agent, "total", data_value!()).await
}

async fn outcomes(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &HopAgent,
) -> anyhow::Result<Vec<String>> {
    invoke(executor, component, agent, "outcomes", data_value!()).await
}

async fn create_release(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &HopAgent,
) -> anyhow::Result<PromiseId> {
    invoke(executor, component, agent, "create_release", data_value!()).await
}

/// The `AgentInvocationStarted` entries of `method` in the agent's oplog.
async fn started(
    executor: &TestWorkerExecutor,
    agent: &HopAgent,
    method: &str,
) -> anyhow::Result<usize> {
    let oplog = executor.get_oplog(&agent.id, OplogIndex::INITIAL).await?;
    Ok(oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(params)
                if matches!(&params.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.method_name == method))
        })
        .count())
}

/// The `PendingAgentInvocation` entries of `method` in the agent's oplog.
async fn pending(
    executor: &TestWorkerExecutor,
    agent: &HopAgent,
    method: &str,
) -> anyhow::Result<usize> {
    let oplog = executor.get_oplog(&agent.id, OplogIndex::INITIAL).await?;
    Ok(oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::PendingAgentInvocation(params)
                if matches!(&params.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.method_name == method))
        })
        .count())
}

/// Polls `read` until `done` holds for its value, for at most 60 seconds.
async fn eventually<T: std::fmt::Debug, F: Future<Output = anyhow::Result<T>>>(
    what: &str,
    mut read: impl FnMut() -> F,
    done: impl Fn(&T) -> bool,
) -> anyhow::Result<T> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let value = read().await?;
        if done(&value) {
            return Ok(value);
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "{what} did not happen; last value: {value:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn running_bound(bound: usize) -> TestExecutorOverrides {
    TestExecutorOverrides {
        configure: Some(Arc::new(move |config| {
            config.limits.max_running_invocations_per_agent = NonZeroUsize::new(bound).unwrap();
        })),
        ..Default::default()
    }
}

/// A→B→A with A serial: B triggers the call back into A and awaits its handle. The trigger is
/// accepted, because nothing waits for it, but the await would wait for A's running invocation,
/// which waits for B, so it fails with `reentrant-call` at once. A runs the triggered call after
/// its invocation. The same call tree without the hop back into A runs.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_serial_agent_queues_a_triggered_call_back_and_refuses_awaiting_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let a = HopAgent::start(&executor, &component, &context, "a", false).await?;
    let b = HopAgent::start(&executor, &component, &context, "b", false).await?;

    let outcome = route(
        &executor,
        &component,
        &a,
        vec![Hop::to(&b), Hop::to(&a)],
        1,
        None,
    )
    .await?;
    assert_eq!(outcome, "err:reentrant-call");
    assert_eq!(
        outcomes(&executor, &component, &b).await?,
        vec!["err:reentrant-call"]
    );
    eventually(
        "A runs the triggered call back",
        || total(&executor, &component, &a),
        |total| *total == 1,
    )
    .await?;
    assert_eq!(started(&executor, &a, "route").await?, 2);

    let outcome = route(&executor, &component, &a, vec![Hop::to(&b)], 1, None).await?;
    assert_eq!(outcome, "ok:1");
    assert_eq!(total(&executor, &component, &b).await?, 1);

    drop(executor);
    Ok(())
}

/// A→B→A with A not serial: B triggers the call back into A and awaits its handle. The call
/// runs next to the invocation it descends from while A has a free running slot. When A's
/// running bound is full, the trigger is accepted, because nothing waits for it, but the await
/// would wait for A's running invocation and fails with `reentrant-call`; A runs the triggered
/// call after that invocation.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_non_serial_agent_runs_a_call_back_only_while_it_has_room(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (bound, expected) in [(2, "ok:1"), (1, "err:reentrant-call")] {
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(deps, &context, running_bound(bound)).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_sdk_rust)
            .store()
            .await?;
        let a = HopAgent::start(&executor, &component, &context, "a", true).await?;
        let b = HopAgent::start(&executor, &component, &context, "b", false).await?;

        let outcome = route(
            &executor,
            &component,
            &a,
            vec![Hop::to(&b), Hop::to(&a)],
            1,
            None,
        )
        .await?;
        assert_eq!(outcome, expected, "running bound {bound}");
        eventually(
            "A runs the call back",
            || total(&executor, &component, &a),
            |total| *total == 1,
        )
        .await?;
        assert_eq!(
            started(&executor, &a, "route").await?,
            2,
            "running bound {bound}"
        );
        drop(executor);
    }
    Ok(())
}

/// An `await()` from outside the call tree on a trigger back into a busy agent. A is not serial
/// and runs one invocation at a time; its running invocation triggers a call back into A and then
/// waits for a release, so the triggered call waits for the slot. Another agent, which does not
/// descend from A's invocation, awaits the triggered call's handle. That await closes no cycle,
/// so when A selects work while its slot stays full, it neither ends the triggered call nor
/// refuses the await. After the release, the triggered call runs and the awaiter gets its result.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_await_from_outside_the_call_tree_keeps_a_waiting_trigger(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The handle await gives no signal when it is registered, and a selection of A gives no
    // signal when it ran; these bound both before the next step.
    const REGISTERED: Duration = Duration::from_secs(1);
    let context = TestContext::new(last_unique_id);
    // A stays resident while its invocation waits for the release, so the waiting invocation
    // keeps the slot and A selects work while the slot is full.
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.limits.max_running_invocations_per_agent = NonZeroUsize::new(1).unwrap();
            config.suspend.wait_suspend_grace = Duration::from_secs(300);
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let a = HopAgent::start(&executor, &component, &context, "a", true).await?;
    let outsider = HopAgent::start(&executor, &component, &context, "outsider", false).await?;
    let release = create_release(&executor, &component, &a).await?;

    let route_params = |path: Vec<Hop>, amount: u64, after: Option<PromiseId>| {
        data_value!(Option::<PromiseId>::None, path, amount, after)
    };
    executor
        .invoke_agent_with_key(
            &component,
            &a.key,
            &IdempotencyKey::fresh(),
            "route",
            route_params(vec![Hop::to(&a).detached()], 1, Some(release.clone())),
        )
        .await?;
    eventually(
        "A's invocation triggers the call back into A",
        || pending(&executor, &a, "route"),
        |pending| *pending == 2,
    )
    .await?;
    let oplog = executor.get_oplog(&a.id, OplogIndex::INITIAL).await?;
    let triggered = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::PendingAgentInvocation(params) => match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.method_name == "route" =>
                {
                    Some(call.invocation_id)
                }
                _ => None,
            },
            _ => None,
        })
        .nth(1)
        .expect("the triggered call is pending");

    let awaited = handle_operation(
        &executor,
        &a.id,
        &outsider.id.agent_id,
        triggered,
        InvocationHandleOperation::Await,
    );
    let drive = async {
        tokio::time::sleep(REGISTERED).await;
        executor
            .invoke_agent_with_key(
                &component,
                &a.key,
                &IdempotencyKey::fresh(),
                "route",
                route_params(Vec::new(), 2, None),
            )
            .await?;
        eventually(
            "A selects work while its slot is full",
            || pending(&executor, &a, "route"),
            |pending| *pending == 3,
        )
        .await?;
        tokio::time::sleep(REGISTERED).await;
        executor
            .complete_promise(&component.environment_id, &release, vec![1])
            .await?;
        anyhow::Ok(())
    };
    let (awaited, driven) = within(SETTLE_TIMEOUT, "the await of the triggered call", async {
        tokio::join!(awaited, drive)
    })
    .await?;
    driven?;

    let awaited = awaited?;
    assert!(
        matches!(
            &awaited,
            invocation_handle_response::Result::Success(InvocationHandleSuccess {
                result: Some(invocation_handle_success::Result::Output(_)),
            })
        ),
        "the outside awaiter gets the triggered call's result: {awaited:?}"
    );
    eventually(
        "A runs every accepted call",
        || total(&executor, &component, &a),
        |total| *total == 3,
    )
    .await?;
    assert_eq!(
        outcomes(&executor, &component, &a).await?,
        vec!["triggered", "ok:1", "ok:3"],
        "the triggered call ran after the invocation that triggered it, before the later call"
    );
    let cancelled = executor
        .get_oplog(&a.id, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::CancelPendingInvocation(_)))
        .count();
    assert_eq!(cancelled, 0, "no accepted call was ended");

    drop(executor);
    Ok(())
}

/// Fan-out: R calls serial A, and at the same time calls B, which calls A. B's call does not
/// descend from an invocation of A, so it waits for A's first call instead of being refused.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_call_from_a_sibling_branch_waits_instead_of_being_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let r = HopAgent::start(&executor, &component, &context, "r", false).await?;
    let a = HopAgent::start(&executor, &component, &context, "a", false).await?;
    let b = HopAgent::start(&executor, &component, &context, "b", false).await?;
    let release = create_release(&executor, &component, &a).await?;

    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &r.key,
            &key,
            "fan_out",
            data_value!(
                vec![Hop::to(&a).before(&release)],
                vec![Hop::to(&b), Hop::to(&a)]
            ),
        )
        .await?;
    eventually(
        "both calls reach A",
        || async {
            let oplog = executor.get_oplog(&a.id, OplogIndex::INITIAL).await?;
            Ok(oplog
                .iter()
                .filter(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::PendingAgentInvocation(params)
                        if matches!(&params.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                            if call.method_name == "route"))
                })
                .count())
        },
        |count| *count == 2,
    )
    .await?;
    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;

    let mut fanned: Vec<String> = executor
        .invoke_and_await_agent_with_key(
            &component,
            &r.key,
            &key,
            "fan_out",
            data_value!(
                vec![Hop::to(&a).before(&release)],
                vec![Hop::to(&b), Hop::to(&a)]
            ),
        )
        .await?
        .into_typed()?;
    fanned.sort();
    assert_eq!(fanned, vec!["ok:1", "ok:2"]);
    assert_eq!(total(&executor, &component, &a).await?, 2);
    assert_eq!(started(&executor, &a, "route").await?, 2);

    drop(executor);
    Ok(())
}

/// X on non-serial A, whose running bound is full, triggers Y on B, and Y triggers a call on A
/// and awaits it. While X runs, the await would wait for X and is refused, and A runs the
/// triggered call after X; once X settled, the same call runs and the await gets its result, on
/// a serial A too.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_call_from_a_triggered_descendant_is_refused_only_while_its_ancestor_occupies_the_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, running_bound(1)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

    // While X runs: X waits for `release` after it triggered Y.
    let a = HopAgent::start(&executor, &component, &context, "a-running", true).await?;
    let b = HopAgent::start(&executor, &component, &context, "b-running", false).await?;
    let release = create_release(&executor, &component, &a).await?;
    let key = IdempotencyKey::fresh();
    let path = vec![Hop::to(&b).detached(), Hop::to(&a)];
    let params = || {
        data_value!(
            Option::<PromiseId>::None,
            path.clone(),
            1u64,
            Some(release.clone())
        )
    };
    executor
        .invoke_agent_with_key(&component, &a.key, &key, "route", params())
        .await?;
    eventually(
        "Y finishes",
        || outcomes(&executor, &component, &b),
        |outcomes| !outcomes.is_empty(),
    )
    .await?;
    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let x: String = executor
        .invoke_and_await_agent_with_key(&component, &a.key, &key, "route", params())
        .await?
        .into_typed()?;
    assert_eq!(x, "triggered");
    assert_eq!(
        outcomes(&executor, &component, &b).await?,
        vec!["err:reentrant-call"]
    );
    eventually(
        "A runs the triggered call after X",
        || total(&executor, &component, &a),
        |total| *total == 1,
    )
    .await?;
    assert_eq!(started(&executor, &a, "route").await?, 2);

    // After X settled: Y waits for `release` before it calls A, and the test completes it only
    // after `total` ran on A, which with a running bound of 1 starts after X settled.
    for shared in [true, false] {
        let a = HopAgent::start(
            &executor,
            &component,
            &context,
            &format!("a-{shared}"),
            shared,
        )
        .await?;
        let b = HopAgent::start(
            &executor,
            &component,
            &context,
            &format!("b-{shared}"),
            false,
        )
        .await?;
        let release = create_release(&executor, &component, &b).await?;
        let x = route(
            &executor,
            &component,
            &a,
            vec![Hop::to(&b).before(&release).detached(), Hop::to(&a)],
            1,
            None,
        )
        .await?;
        assert_eq!(x, "triggered");
        assert_eq!(total(&executor, &component, &a).await?, 0);
        executor
            .complete_promise(&component.environment_id, &release, vec![1])
            .await?;
        let y = eventually(
            "Y finishes",
            || outcomes(&executor, &component, &b),
            |outcomes| !outcomes.is_empty(),
        )
        .await?;
        assert_eq!(y, vec!["ok:1"], "shared {shared}");
        assert_eq!(total(&executor, &component, &a).await?, 1);
    }

    drop(executor);
    Ok(())
}

/// An agent that triggers itself 100 times in a chain while outside calls read it: every call is
/// accepted and runs, and each persisted request lists its direct predecessor and only earlier
/// chain invocations on the agent. A step drops the steps that ended before it made its call, so
/// on a serial agent, where a step starts only after the one before it ended, each request lists
/// exactly its predecessor. An outside call that ends after the next step began leaves that
/// step's ancestry alone.
#[test]
#[timeout("300s")]
#[tracing::instrument]
async fn a_self_trigger_chain_runs_and_lists_only_the_steps_that_have_not_ended(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

    for shared in [true, false] {
        let a = HopAgent::start(
            &executor,
            &component,
            &context,
            &format!("a-{shared}"),
            shared,
        )
        .await?;

        let first: u64 = invoke(&executor, &component, &a, "chain", data_value!(100u64)).await?;
        assert!(first >= 1);
        // Reading the total while the chain runs interleaves outside invocations with its steps.
        eventually(
            "the chain ends",
            || total(&executor, &component, &a),
            |total| *total == 101,
        )
        .await?;
        assert_eq!(
            outcomes(&executor, &component, &a).await?,
            Vec::<String>::new()
        );

        let oplog = executor.get_oplog(&a.id, OplogIndex::INITIAL).await?;
        let mut chain_ids = Vec::new();
        let mut listed = Vec::new();
        for entry in &oplog {
            if let PublicOplogEntry::PendingAgentInvocation(params) = &entry.entry
                && let PublicAgentInvocation::AgentMethodInvocation(call) = &params.invocation
                && call.method_name == "chain"
            {
                chain_ids.push(call.invocation_id.to_string());
                let here: Vec<_> = params
                    .ancestors
                    .iter()
                    .filter(|ancestors| ancestors.agent_id == a.id.agent_id)
                    .flat_map(|ancestors| ancestors.invocation_ids.iter().map(ToString::to_string))
                    .collect();
                listed.push(here);
            }
        }
        assert_eq!(chain_ids.len(), 101, "shared {shared}");
        assert!(listed[0].is_empty(), "shared {shared}");
        for (step, here) in listed.iter().enumerate().skip(1) {
            let predecessor = &chain_ids[step - 1];
            if shared {
                assert!(
                    here.contains(predecessor),
                    "shared chain step {step} lists {here:?}"
                );
                assert!(
                    here.iter().all(|id| chain_ids[..step].contains(id)),
                    "shared chain step {step} lists {here:?}"
                );
            } else {
                assert_eq!(here, &vec![predecessor.clone()], "serial chain step {step}");
            }
        }
    }

    drop(executor);
    Ok(())
}

/// An agent that triggers itself gets a new invocation: a serial agent runs it after the caller,
/// because nothing waits for it, and a non-serial one runs it next to the caller.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_self_trigger_runs_on_serial_and_non_serial_agents(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

    for shared in [false, true] {
        let agent = HopAgent::start(
            &executor,
            &component,
            &context,
            &format!("chain-{shared}"),
            shared,
        )
        .await?;
        let _: u64 = invoke(&executor, &component, &agent, "chain", data_value!(1u64)).await?;
        eventually(
            "the triggered call runs",
            || total(&executor, &component, &agent),
            |total| *total == 2,
        )
        .await?;
        assert_eq!(
            outcomes(&executor, &component, &agent).await?,
            Vec::<String>::new(),
            "shared {shared}"
        );
        assert_eq!(
            started(&executor, &agent, "chain").await?,
            2,
            "shared {shared}"
        );
    }

    drop(executor);
    Ok(())
}

/// X on non-serial A, whose running bound is full, triggers a call on A and waits for `release`.
/// The trigger would wait for X, but nothing waits for it, so it stays pending across a restart
/// of the executor and runs after X.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_pending_self_trigger_that_waits_for_its_caller_survives_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, running_bound(1)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let a = HopAgent::start(&executor, &component, &context, "a", true).await?;
    let release = create_release(&executor, &component, &a).await?;
    let key = IdempotencyKey::fresh();
    let params = || {
        data_value!(
            Option::<PromiseId>::None,
            vec![Hop::to(&a).detached()],
            1u64,
            Some(release.clone())
        )
    };
    executor
        .invoke_agent_with_key(&component, &a.key, &key, "route", params())
        .await?;
    eventually(
        "X triggers the call on A",
        || pending(&executor, &a, "route"),
        |pending| *pending == 2,
    )
    .await?;

    let executor = executor.restart(Teardown::Shutdown).await?;
    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let x: String = executor
        .invoke_and_await_agent_with_key(&component, &a.key, &key, "route", params())
        .await?
        .into_typed()?;
    assert_eq!(x, "triggered");
    eventually(
        "A runs the triggered call after X",
        || total(&executor, &component, &a),
        |total| *total == 1,
    )
    .await?;
    assert_eq!(started(&executor, &a, "route").await?, 2);

    drop(executor);
    Ok(())
}

/// An agent schedules a call on itself and awaits the handle before the call starts. A serial
/// agent's await would wait for the awaiting invocation and is refused, and the accepted
/// schedule still runs at its time; a non-serial agent's await waits and gets the result.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_await_on_an_unstarted_self_schedule_is_refused_only_when_it_would_wait_for_itself(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let serial = HopAgent::start(&executor, &component, &context, "serial", false).await?;
    let shared = HopAgent::start(&executor, &component, &context, "shared", true).await?;

    let outcome: String = invoke(
        &executor,
        &component,
        &serial,
        "schedule_self_then_await",
        data_value!(2u64),
    )
    .await?;
    assert_eq!(outcome, "err:reentrant-call");
    eventually(
        "the scheduled call runs",
        || total(&executor, &component, &serial),
        |total| *total == 1,
    )
    .await?;

    let outcome: String = invoke(
        &executor,
        &component,
        &shared,
        "schedule_self_then_await",
        data_value!(2u64),
    )
    .await?;
    assert_eq!(outcome, "ok:1");
    assert_eq!(started(&executor, &shared, "route").await?, 1);

    drop(executor);
    Ok(())
}

/// The pending bound: an outside caller past it is refused with `PendingBoundFull` and the
/// configured `Retry-After`, and its request is not accepted. An agent caller past it never
/// sees the refusal: it retries with the same key no sooner than `Retry-After`, inline or, when
/// `Retry-After` is longer than `max_in_function_retry_delay`, through the durable wait that
/// records the retry time, and the target runs its call once. A scheduled call that becomes due
/// while the bound is full is not refused and runs.
#[test]
#[timeout("300s")]
#[tracing::instrument]
async fn the_pending_bound_refuses_outside_callers_and_delays_agent_callers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const RETRY_AFTER: Duration = Duration::from_secs(3);
    for durable_wait in [false, true] {
        let context = TestContext::new(last_unique_id);
        let overrides = TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.limits.max_pending_invocations_per_agent = NonZeroUsize::new(1).unwrap();
                config.limits.pending_bound_retry_after = RETRY_AFTER;
                if durable_wait {
                    config.max_in_function_retry_delay = Duration::from_secs(1);
                }
            })),
            ..Default::default()
        };
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_sdk_rust)
            .store()
            .await?;
        let target = HopAgent::start(&executor, &component, &context, "target", false).await?;
        let caller = HopAgent::start(&executor, &component, &context, "caller", false).await?;
        let scheduler =
            HopAgent::start(&executor, &component, &context, "scheduler", false).await?;
        let release = create_release(&executor, &component, &target).await?;

        let route_params = |release: Option<PromiseId>, amount: u64| {
            data_value!(
                release,
                Vec::<Hop>::new(),
                amount,
                Option::<PromiseId>::None
            )
        };
        executor
            .invoke_agent_with_key(
                &component,
                &target.key,
                &IdempotencyKey::fresh(),
                "route",
                route_params(Some(release.clone()), 1),
            )
            .await?;
        eventually(
            "the first call starts",
            || started(&executor, &target, "route"),
            |started| *started == 1,
        )
        .await?;
        executor
            .invoke_agent_with_key(
                &component,
                &target.key,
                &IdempotencyKey::fresh(),
                "route",
                route_params(None, 2),
            )
            .await?;

        let refused = executor
            .invoke_agent_with_key(
                &component,
                &target.key,
                &IdempotencyKey::fresh(),
                "route",
                route_params(None, 8),
            )
            .await
            .expect_err("the pending bound is full");
        let rejection = refused.invocation_error().expect("typed rejection");
        assert_eq!(
            rejection.rejection_reason(),
            Some(InvocationRejectionReason::PendingBoundFull)
        );
        assert!(
            matches!(
                rejection.worker_error(),
                Some(WorkerExecutorError::PendingBoundFull { retry_after_seconds, .. })
                    if *retry_after_seconds == RETRY_AFTER.as_secs()
            ),
            "{:?}",
            rejection.worker_error()
        );

        let scheduled: String = invoke(
            &executor,
            &component,
            &scheduler,
            "schedule_route_on",
            data_value!(Hop::to(&target), 16u64, 1u64),
        )
        .await?;
        assert_eq!(scheduled, "scheduled");

        let call = IdempotencyKey::fresh();
        let params = || {
            data_value!(
                Option::<PromiseId>::None,
                vec![Hop::to(&target)],
                4u64,
                Option::<PromiseId>::None
            )
        };
        let called_at = tokio::time::Instant::now();
        executor
            .invoke_agent_with_key(&component, &caller.key, &call, "route", params())
            .await?;
        // The schedule becomes due while the bound is still full.
        tokio::time::sleep(Duration::from_secs(2)).await;
        executor
            .complete_promise(&component.environment_id, &release, vec![1])
            .await?;
        let outcome: String = executor
            .invoke_and_await_agent_with_key(&component, &caller.key, &call, "route", params())
            .await?
            .into_typed()?;
        let waited = called_at.elapsed();

        assert!(
            outcome.starts_with("ok:"),
            "durable wait {durable_wait}: {outcome}"
        );
        assert!(
            waited >= RETRY_AFTER,
            "the agent caller retried after {waited:?}, before Retry-After"
        );
        eventually(
            "every accepted call runs once",
            || total(&executor, &component, &target),
            |total| *total == 23,
        )
        .await?;
        assert_eq!(started(&executor, &target, "route").await?, 4);

        let retries: Vec<_> = executor
            .get_oplog(&caller.id, OplogIndex::INITIAL)
            .await?
            .into_iter()
            .filter_map(|entry| match entry.entry {
                PublicOplogEntry::Error(params) => params.retry_at.map(|at| (params.timestamp, at)),
                _ => None,
            })
            .collect();
        assert!(!retries.is_empty(), "the caller retried the refused call");
        // `retry_at` is computed before the error entry is written, and the entry's timestamp is
        // taken when it is written, so a loaded executor can stamp the entry some time after the
        // decision. The slack is far below `RETRY_AFTER`, so a retry after only the policy's own
        // delay still fails the check.
        const STAMP_SLACK: Duration = Duration::from_millis(500);
        for (failed_at, retry_at) in retries {
            assert!(
                retry_at.to_millis() + STAMP_SLACK.as_millis() as u64
                    >= failed_at.to_millis() + RETRY_AFTER.as_millis() as u64,
                "durable wait {durable_wait}: the caller retries no sooner than Retry-After \
                 ({failed_at:?} -> {retry_at:?})"
            );
        }
        drop(executor);
    }
    Ok(())
}

/// Background work of a serial agent that outlives its invocation's result keeps the
/// invocation's call tree: awaiting a cycle from it back into the agent is refused, and the agent
/// runs the triggered call back after the background work ended.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_cycle_from_background_work_of_a_serial_agent_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let a = HopAgent::start(&executor, &component, &context, "a", false).await?;
    let b = HopAgent::start(&executor, &component, &context, "b", false).await?;

    let returned: String = invoke(
        &executor,
        &component,
        &a,
        "route_in_background",
        data_value!(vec![Hop::to(&b), Hop::to(&a)]),
    )
    .await?;
    assert_eq!(returned, "returned");
    let outcomes = eventually(
        "the background call ends",
        || outcomes(&executor, &component, &a),
        |outcomes| !outcomes.is_empty(),
    )
    .await?;
    assert_eq!(outcomes, vec!["err:reentrant-call"]);
    eventually(
        "A runs the triggered call back",
        || total(&executor, &component, &a),
        |total| *total == 1,
    )
    .await?;
    assert_eq!(started(&executor, &a, "route").await?, 1);

    drop(executor);
    Ok(())
}

/// The executor for the tests of background work of a settled invocation: `bound` running
/// invocations, and no suspension while an invocation waits for a promise, so it keeps its slot.
fn resident_running_bound(bound: usize) -> TestExecutorOverrides {
    TestExecutorOverrides {
        configure: Some(Arc::new(move |config| {
            configure_resident_running_bound(config, bound);
        })),
        ..Default::default()
    }
}

fn configure_resident_running_bound(config: &mut GolemConfig, bound: usize) {
    config.limits.max_running_invocations_per_agent = NonZeroUsize::new(bound).unwrap();
    config.suspend.wait_suspend_grace = Duration::from_secs(300);
}

/// An invocation of non-serial A leaves background work and settles. A second invocation of A
/// wakes that work and waits on in-guest state for it, and the work routes a call along the path
/// that `path` builds from A and serial B. Returns the outcomes on A in order, after every call that
/// A accepted ran: the outcome that the background work read, and one for each such call.
async fn late_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_sdk_rust: &PrecompiledComponent,
    bound: usize,
    path: impl Fn(&HopAgent, &HopAgent) -> Vec<Hop>,
) -> anyhow::Result<Vec<String>> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, resident_running_bound(bound)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let a = HopAgent::start(&executor, &component, &context, "a", true).await?;
    let b = HopAgent::start(&executor, &component, &context, "b", false).await?;

    let _: String = invoke(
        &executor,
        &component,
        &a,
        "route_when_woken",
        data_value!(path(&a, &b)),
    )
    .await?;
    await_settled(&executor, &a.id, "route_when_woken").await?;
    let _: String = within(
        SETTLE_TIMEOUT,
        "the invocation that wakes the late call",
        invoke(
            &executor,
            &component,
            &a,
            "wake_and_wait",
            data_value!(Option::<PromiseId>::None),
        ),
    )
    .await??;

    let accepted = pending(&executor, &a, "route").await?;
    let outcomes = eventually(
        "A runs every accepted call",
        || outcomes(&executor, &component, &a),
        |outcomes| outcomes.len() == accepted + 1,
    )
    .await?;
    drop(executor);
    Ok(outcomes)
}

/// Background work of a settled invocation calls its own agent. The invocation that woke it
/// fills the agent and waits for it, so an awaited self-call would never start: it is refused
/// and never accepted. An `await()` on a triggered self-call is refused too, and the trigger
/// runs later.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_late_self_call_is_refused_on_a_full_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let awaited = late_call(last_unique_id, deps, agent_sdk_rust, 1, |a, _| {
        vec![Hop::to(a).awaited()]
    })
    .await?;
    let triggered = late_call(last_unique_id, deps, agent_sdk_rust, 1, |a, _| {
        vec![Hop::to(a)]
    })
    .await?;

    assert_eq!(
        awaited,
        vec!["err:reentrant-call"],
        "A never accepts the awaited call"
    );
    assert_eq!(
        triggered,
        vec!["err:reentrant-call", "ok:1"],
        "A runs the triggered call after the refused await"
    );
    Ok(())
}

/// The A→B→A form of `a_late_self_call_is_refused_on_a_full_agent`: the background work waits for
/// B, and B's call back into A would wait for the invocation that waits for that work.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_late_cycle_through_another_agent_is_refused_on_a_full_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let awaited = late_call(last_unique_id, deps, agent_sdk_rust, 1, |a, b| {
        vec![Hop::to(b).awaited(), Hop::to(a).awaited()]
    })
    .await?;
    let triggered = late_call(last_unique_id, deps, agent_sdk_rust, 1, |a, b| {
        vec![Hop::to(b).awaited(), Hop::to(a)]
    })
    .await?;

    assert_eq!(
        awaited,
        vec!["err:reentrant-call"],
        "A never accepts the awaited call"
    );
    assert_eq!(
        triggered,
        vec!["err:reentrant-call", "ok:1"],
        "A runs the triggered call after the refused await"
    );
    Ok(())
}

/// With a free running slot, a late call back into its own agent starts beside the invocation
/// that waits for it.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_late_call_back_runs_on_an_agent_with_room(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let self_call = late_call(last_unique_id, deps, agent_sdk_rust, 2, |a, _| {
        vec![Hop::to(a).awaited()]
    })
    .await?;
    let cycle = late_call(last_unique_id, deps, agent_sdk_rust, 2, |a, b| {
        vec![Hop::to(b).awaited(), Hop::to(a).awaited()]
    })
    .await?;

    assert_eq!(self_call, vec!["ok:1", "ok:1"]);
    assert_eq!(cycle, vec!["ok:1", "ok:1"]);
    Ok(())
}

/// A settled invocation of non-serial A, which runs one invocation at a time. It left background
/// work that waits on in-guest state, and it triggered B and C, which wait for `call_back` and
/// `second_call_back` before they call A.
struct ParkedAncestor {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    a: HopAgent,
    b: HopAgent,
    c: HopAgent,
    call_back: PromiseId,
    second_call_back: PromiseId,
    /// Releases a hop through C that the first path can take before it reaches B.
    relay: PromiseId,
    /// Ends the background work once it is woken.
    work: PromiseId,
    awaits: ObservedAwaits,
}

impl ParkedAncestor {
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        agent_sdk_rust: &PrecompiledComponent,
        call_back_with: impl Fn(&HopAgent) -> Hop,
    ) -> anyhow::Result<Self> {
        Self::start_with_work(
            last_unique_id,
            deps,
            agent_sdk_rust,
            |_, _, _| Vec::new(),
            call_back_with,
            "wait_when_woken",
            |work, paths| data_value!(work, paths),
        )
        .await
    }

    /// Starts the ancestor with `method`, whose parameters `params` makes from the promise that
    /// ends the background work and the paths of the calls back. The first path takes the hops
    /// that `via` makes from A, C and the relay promise before it reaches B.
    async fn start_with_work(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        agent_sdk_rust: &PrecompiledComponent,
        via: impl FnOnce(&HopAgent, &HopAgent, &PromiseId) -> Vec<Hop>,
        call_back_with: impl Fn(&HopAgent) -> Hop,
        method: &str,
        params: impl FnOnce(PromiseId, Vec<Vec<Hop>>) -> TypedSchemaValue,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let awaits = ObservedAwaits::default();
        let overrides = awaits.overrides(|config| {
            configure_resident_running_bound(config, 1);
            // The recorded payloads live in blob storage, where a test can hold their reads.
            config.oplog.max_payload_size = 1;
        });
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_sdk_rust)
            .store()
            .await?;
        let a = HopAgent::start(&executor, &component, &context, "a", true).await?;
        let b = HopAgent::start(&executor, &component, &context, "b", false).await?;
        let c = HopAgent::start(&executor, &component, &context, "c", false).await?;
        let call_back = create_release(&executor, &component, &b).await?;
        let second_call_back = create_release(&executor, &component, &c).await?;
        let relay = create_release(&executor, &component, &c).await?;
        let work = create_release(&executor, &component, &a).await?;
        let _: Vec<String> = invoke(
            &executor,
            &component,
            &a,
            method,
            params(
                work.clone(),
                vec![
                    via(&a, &c, &relay)
                        .into_iter()
                        .chain([
                            Hop::to(&b).before(&call_back).detached(),
                            call_back_with(&a),
                        ])
                        .collect(),
                    vec![
                        Hop::to(&c).before(&second_call_back).detached(),
                        Hop::to(&a).awaited(),
                    ],
                ],
            ),
        )
        .await?;
        await_settled(&executor, &a.id, method).await?;
        Ok(Self {
            executor,
            component,
            a,
            b,
            c,
            call_back,
            second_call_back,
            relay,
            work,
            awaits,
        })
    }

    /// Fills A with an invocation of `method`.
    async fn fill(&self, method: &str, params: TypedSchemaValue) -> anyhow::Result<()> {
        self.executor
            .invoke_agent_with_key(
                &self.component,
                &self.a.key,
                &IdempotencyKey::fresh(),
                method,
                params,
            )
            .await?;
        eventually(
            "the invocation that fills A starts",
            || started(&self.executor, &self.a, method),
            |started| *started == 1,
        )
        .await?;
        Ok(())
    }

    /// Fills A with an invocation that wakes the background work and waits for it, then waits until
    /// the oplog holds the open promise wait of that work.
    async fn wake_work_and_fill(&self) -> anyhow::Result<()> {
        self.fill("wake_and_wait", data_value!(Option::<PromiseId>::None))
            .await?;
        eventually(
            "the woken work waits for its promise",
            || async {
                // The `Start` of the wait is buffered, and the replay needs it.
                self.executor.commit_oplog(&self.a.id.agent_id).await?;
                let oplog = self
                    .executor
                    .get_oplog(&self.a.id, OplogIndex::INITIAL)
                    .await?;
                Ok(oplog
                    .starts_of(PROMISE_WAIT_FN)
                    .iter()
                    .filter(|start| oplog.call(start.oplog_index).terminal_count() == 0)
                    .count())
            },
            |waiting| *waiting == 1,
        )
        .await?;
        Ok(())
    }

    /// Fills A with an invocation of `method`, then lets B call A until A holds that call pending.
    async fn queue_call_back(
        &self,
        method: &str,
        params: TypedSchemaValue,
        accepted_before: usize,
    ) -> anyhow::Result<()> {
        self.fill(method, params).await?;
        self.complete(&self.call_back).await?;
        self.await_pending_routes(accepted_before + 1).await
    }

    async fn await_pending_routes(&self, count: usize) -> anyhow::Result<()> {
        eventually(
            "A accepts the call back",
            || pending(&self.executor, &self.a, "route"),
            |pending| *pending == count,
        )
        .await?;
        Ok(())
    }

    /// Whether the `route` invocation of B, which calls A back, has no result yet.
    async fn b_still_waits(&self) -> anyhow::Result<bool> {
        let oplog = self
            .executor
            .get_oplog(&self.b.id, OplogIndex::INITIAL)
            .await?;
        let route = oplog.method_starts("route");
        let [route] = route.as_slice() else {
            anyhow::bail!("B runs one route invocation: {route:?}");
        };
        Ok(!oplog.iter().any(|entry| {
            entry.oplog_index > route.oplog_index
                && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
        }))
    }

    /// Crashes A in place and holds its replay at the storage read of the recorded result of the
    /// first trigger, a completed import of the settled invocation. Dropping the sender lets the
    /// replay go on.
    async fn crash_and_hold_replay(&self) -> anyhow::Result<tokio::sync::oneshot::Sender<()>> {
        let stored = self.executor.stored_oplog(&self.a.id.agent_id).await;
        let trigger = stored
            .iter()
            .position(|entry| {
                matches!(entry, OplogEntry::Start { function_name, .. }
                    if function_name.to_string() == TRIGGER_FN)
            })
            .expect("A triggered B");
        let trigger = OplogIndex::from_u64(trigger as u64 + 1);
        let recorded = stored
            .iter()
            .find_map(|entry| match entry {
                OplogEntry::End {
                    start_index,
                    response: Some(OplogPayload::External { payload_id, .. }),
                    ..
                } if *start_index == trigger => Some(payload_id.clone()),
                _ => None,
            })
            .expect("the result of the trigger lives in blob storage");
        let (held, release) = self
            .executor
            .gate_next_oplog_payload_read(&self.a.id.agent_id, recorded);
        self.executor.simulated_crash(&self.a.id).await?;
        within(GATE_TIMEOUT, "the replay of the completed trigger", held).await??;
        Ok(release)
    }

    async fn complete(&self, promise: &PromiseId) -> anyhow::Result<()> {
        self.executor
            .complete_promise(&self.component.environment_id, promise, vec![1])
            .await?;
        Ok(())
    }

    /// Checks that A runs the call that B triggered, once, and adds its amount once.
    async fn assert_a_runs_the_call_back_once(&self) -> anyhow::Result<()> {
        let on_a = eventually(
            "A runs the triggered call",
            || outcomes(&self.executor, &self.component, &self.a),
            |outcomes| !outcomes.is_empty(),
        )
        .await?;
        assert_eq!(on_a, vec!["ok:1"]);
        assert_eq!(started(&self.executor, &self.a, "route").await?, 1);
        assert_eq!(total(&self.executor, &self.component, &self.a).await?, 1);
        Ok(())
    }

    async fn outcome_on_b(&self) -> anyhow::Result<Vec<String>> {
        eventually(
            "B's call back into A ends",
            || outcomes(&self.executor, &self.component, &self.b),
            |outcomes| !outcomes.is_empty(),
        )
        .await
    }
}

/// Background work that waits only on in-guest state does not occupy its agent: a call that
/// descends from its settled invocation waits for the running slot and then runs.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_call_from_the_tree_of_parked_background_work_waits_for_its_turn(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let parked = ParkedAncestor::start(last_unique_id, deps, agent_sdk_rust, |a| {
        Hop::to(a).awaited()
    })
    .await?;
    let slot = create_release(&parked.executor, &parked.component, &parked.a).await?;
    parked
        .queue_call_back(
            "route",
            data_value!(
                Some(slot.clone()),
                Vec::<Hop>::new(),
                2u64,
                Option::<PromiseId>::None
            ),
            1,
        )
        .await?;

    parked.complete(&slot).await?;
    assert_eq!(parked.outcome_on_b().await?, vec!["ok:3"]);
    Ok(())
}

/// The woken background work of B's ancestor waits only for its own cancel request, which is
/// passive. It does not occupy A, so B's call waits for the slot as it does beside parked work.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_call_from_the_tree_of_work_that_waits_for_its_cancel_request_waits_for_its_turn(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let parked = ParkedAncestor::start_with_work(
        last_unique_id,
        deps,
        agent_sdk_rust,
        |_, _, _| Vec::new(),
        |a| Hop::to(a).awaited(),
        "watch_cancel_when_woken",
        |_, paths| data_value!(paths),
    )
    .await?;
    let woken: String = invoke(
        &parked.executor,
        &parked.component,
        &parked.a,
        "wake_and_wait",
        data_value!(Option::<PromiseId>::None),
    )
    .await?;
    assert_eq!(woken, "woken work ended");
    let slot = create_release(&parked.executor, &parked.component, &parked.a).await?;
    parked
        .queue_call_back(
            "route",
            data_value!(
                Some(slot.clone()),
                Vec::<Hop>::new(),
                2u64,
                Option::<PromiseId>::None
            ),
            1,
        )
        .await?;

    parked.complete(&slot).await?;
    assert_eq!(parked.outcome_on_b().await?, vec!["ok:3"]);
    Ok(())
}

/// B's call waits in A while the background work of its ancestor is parked. The invocation that
/// fills A then wakes that work and waits for it, and the work waits for a promise. The work now
/// occupies A, so A ends the waiting call.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_waiting_call_is_ended_when_the_parked_work_of_its_ancestor_becomes_live(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let parked = ParkedAncestor::start(last_unique_id, deps, agent_sdk_rust, |a| {
        Hop::to(a).awaited()
    })
    .await?;
    let wake = create_release(&parked.executor, &parked.component, &parked.a).await?;
    parked
        .queue_call_back("wake_and_wait", data_value!(Some(wake.clone())), 0)
        .await?;

    parked.complete(&wake).await?;
    assert_eq!(parked.outcome_on_b().await?, vec!["err:reentrant-call"]);
    parked.complete(&parked.work).await?;
    await_settled(&parked.executor, &parked.a.id, "wake_and_wait").await?;
    assert_eq!(started(&parked.executor, &parked.a, "route").await?, 0);
    Ok(())
}

/// Like `a_waiting_call_is_ended_when_the_parked_work_of_its_ancestor_becomes_live`, with an
/// older ancestor. The settled invocation X with the parked work routes through C, which starts Y
/// on A after X settled, and Y triggers B and ends. Y lists X, which has ended, but whose work can
/// still run. When that work becomes live, X occupies A, so A ends B's waiting call, which
/// descends from X through Y.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_waiting_call_is_ended_when_the_parked_work_of_an_older_ancestor_becomes_live(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let parked = ParkedAncestor::start_with_work(
        last_unique_id,
        deps,
        agent_sdk_rust,
        |a, c, relay| vec![Hop::to(c).before(relay).detached(), Hop::to(a).detached()],
        |a| Hop::to(a).awaited(),
        "wait_when_woken",
        |work, paths| data_value!(work, paths),
    )
    .await?;
    parked.complete(&parked.relay).await?;
    await_settled(&parked.executor, &parked.a.id, "route").await?;
    let wake = create_release(&parked.executor, &parked.component, &parked.a).await?;
    // A accepted Y as a `route` invocation before B's call.
    parked
        .queue_call_back("wake_and_wait", data_value!(Some(wake.clone())), 1)
        .await?;

    parked.complete(&wake).await?;
    assert_eq!(
        parked.outcome_on_b().await?,
        vec!["err:reentrant-call"],
        "Y passes X, whose work can still run, to B's call"
    );
    parked.complete(&parked.work).await?;
    await_settled(&parked.executor, &parked.a.id, "wake_and_wait").await?;
    assert_eq!(
        started(&parked.executor, &parked.a, "route").await?,
        1,
        "A ran Y alone, not B's call"
    );
    Ok(())
}

/// Like `a_waiting_call_is_ended_when_the_parked_work_of_its_ancestor_becomes_live`, with a
/// triggered call: B awaits its handle. Only that await is refused, and A runs the call later.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_waiting_await_is_refused_when_the_parked_work_of_its_ancestor_becomes_live(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let parked = ParkedAncestor::start(last_unique_id, deps, agent_sdk_rust, Hop::to).await?;
    let wake = create_release(&parked.executor, &parked.component, &parked.a).await?;
    parked
        .queue_call_back("wake_and_wait", data_value!(Some(wake.clone())), 0)
        .await?;
    parked.awaits.wait_for(1).await?;

    parked.complete(&wake).await?;
    assert_eq!(parked.outcome_on_b().await?, vec!["err:reentrant-call"]);
    parked.complete(&parked.work).await?;
    parked.assert_a_runs_the_call_back_once().await
}

/// A crash of A alone changes nothing for a call from the tree of its parked background work.
/// B's await waits while the replay of A repeats a completed import of the settled invocation, and
/// A accepts C's awaited call meanwhile. Both calls get their slot after the recovery, as without
/// the crash.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn calls_from_the_tree_of_parked_background_work_wait_through_a_replay_of_its_imports(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let parked = ParkedAncestor::start(last_unique_id, deps, agent_sdk_rust, Hop::to).await?;
    let slot = create_release(&parked.executor, &parked.component, &parked.a).await?;
    parked
        .queue_call_back(
            "route",
            data_value!(
                Some(slot.clone()),
                Vec::<Hop>::new(),
                2u64,
                Option::<PromiseId>::None
            ),
            1,
        )
        .await?;
    parked.awaits.wait_for(1).await?;

    let release_replay = parked.crash_and_hold_replay().await?;
    parked.complete(&parked.second_call_back).await?;
    parked.await_pending_routes(3).await?;
    assert!(
        parked.b_still_waits().await?,
        "the replayed import refused B's await"
    );
    let _ = release_replay.send(());
    parked.complete(&slot).await?;

    assert_eq!(parked.outcome_on_b().await?, vec!["ok:3"]);
    let on_c = eventually(
        "C's call back into A ends",
        || outcomes(&parked.executor, &parked.component, &parked.c),
        |outcomes| !outcomes.is_empty(),
    )
    .await?;
    assert_eq!(on_c, vec!["ok:4"]);
    Ok(())
}

/// The background work of the settled ancestor waits for a promise when A crashes, so its host call
/// is incomplete and goes on after the replay. B begins its await during the replay. The await is
/// refused once A runs live again, before that work ends.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_await_begun_during_a_replay_is_refused_when_the_incomplete_work_goes_on(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let parked = ParkedAncestor::start(last_unique_id, deps, agent_sdk_rust, Hop::to).await?;
    parked.wake_work_and_fill().await?;

    let release_replay = parked.crash_and_hold_replay().await?;
    parked.complete(&parked.call_back).await?;
    parked.awaits.wait_for(1).await?;
    assert!(parked.b_still_waits().await?);
    let _ = release_replay.send(());

    assert_eq!(parked.outcome_on_b().await?, vec!["err:reentrant-call"]);
    parked.complete(&parked.work).await?;
    parked.assert_a_runs_the_call_back_once().await
}

/// Like `an_await_begun_during_a_replay_is_refused_when_the_incomplete_work_goes_on`, with an awaited
/// call: A accepts it during the replay, and ends it without running it once A runs live again.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_call_queued_during_a_replay_is_ended_when_the_incomplete_work_goes_on(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let parked = ParkedAncestor::start(last_unique_id, deps, agent_sdk_rust, |a| {
        Hop::to(a).awaited()
    })
    .await?;
    parked.wake_work_and_fill().await?;

    let release_replay = parked.crash_and_hold_replay().await?;
    parked.complete(&parked.call_back).await?;
    parked.await_pending_routes(1).await?;
    assert!(parked.b_still_waits().await?);
    let _ = release_replay.send(());

    assert_eq!(parked.outcome_on_b().await?, vec!["err:reentrant-call"]);
    parked.complete(&parked.work).await?;
    await_settled(&parked.executor, &parked.a.id, "wake_and_wait").await?;
    assert_eq!(started(&parked.executor, &parked.a, "route").await?, 0);
    Ok(())
}

/// An operator interrupts and resumes A while B awaits its pending call. The await goes on in the
/// resumed A, so it is refused when the parked work of its ancestor starts a host call there.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_waiting_await_is_refused_after_an_interrupt_and_a_resume_of_its_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let parked = ParkedAncestor::start(last_unique_id, deps, agent_sdk_rust, Hop::to).await?;
    let wake = create_release(&parked.executor, &parked.component, &parked.a).await?;
    parked
        .queue_call_back("wake_and_wait", data_value!(Some(wake.clone())), 0)
        .await?;
    parked.awaits.wait_for(1).await?;

    parked.executor.interrupt(&parked.a.id).await?;
    parked.executor.resume(&parked.a.id, false).await?;
    parked.complete(&wake).await?;

    assert_eq!(parked.outcome_on_b().await?, vec!["err:reentrant-call"]);
    parked.complete(&parked.work).await?;
    parked.assert_a_runs_the_call_back_once().await
}

/// A call that creates its target runs the constructor with the call's call tree. A creator
/// that calls `upsert` waits in that import until the constructor ends, so a
/// constructor that awaits a call back to its creator is refused, on a serial creator and on a
/// creator that is not serial and has a free running slot, instead of hanging. Each creator
/// accepts the triggered call, because nothing waits for it, and runs it after its invocation.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_constructor_that_calls_its_creator_back_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    for shared in [false, true] {
        let creator = HopAgent::start(
            &executor,
            &component,
            &context,
            &format!("creator-{shared}"),
            shared,
        )
        .await?;
        let outcome: String = invoke(
            &executor,
            &component,
            &creator,
            "create_callback",
            data_value!(format!("{}-callback-{shared}", context.redis_prefix())),
        )
        .await?;
        assert_eq!(outcome, "err:reentrant-call", "shared {shared}");
        eventually(
            "the creator runs the triggered call",
            || started(&executor, &creator, "total"),
            |starts| *starts == 1,
        )
        .await?;
    }

    drop(executor);
    Ok(())
}

/// A non-serial agent's constructor that triggers a call on the agent itself and awaits it is
/// refused at the await, because nothing starts while the constructor runs; the triggered call,
/// like a schedule from the constructor, is accepted and runs after it.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_constructor_self_await_is_refused_and_its_self_call_runs_after_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    for (schedule, expected) in [(false, "err:reentrant-call"), (true, "scheduled")] {
        let key = agent_key!(
            "SelfCallingConstructor",
            format!("{}-{schedule}", context.redis_prefix()),
            schedule
        );
        executor.start_agent(&component.id, key.clone()).await?;
        let outcome: String = executor
            .invoke_and_await_agent(&component, &key, "constructor_outcome", data_value!())
            .await?
            .into_typed()?;
        assert_eq!(outcome, expected, "schedule {schedule}");
        let read = || async {
            executor
                .invoke_and_await_agent(&component, &key, "bumps", data_value!())
                .await?
                .into_typed::<u64>()
        };
        eventually("the bump runs after the constructor", read, |n| *n == 1).await?;
    }

    drop(executor);
    Ok(())
}

/// Serial A awaits non-serial B, and B awaits `peek` on A, with each awaited call sent as an
/// invocation session through the worker service. The session that comes back to A carries A's
/// call tree, so A refuses it with `reentrant-call` at once. Without the call tree, A would queue
/// the read behind the invocation that waits for B, and the call tree would wait for itself.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_awaited_call_back_through_the_worker_service_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let RemoteStreamingRpc { executor, evidence } =
        start_with_remote_streaming_rpc(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let a = HopAgent::start(&executor, &component, &context, "a", false).await?;
    let b = HopAgent::start(&executor, &component, &context, "b", true).await?;

    let via: String = within(
        SETTLE_TIMEOUT,
        "the awaited call back into A",
        invoke(
            &executor,
            &component,
            &a,
            "peek_via",
            data_value!(b.name.clone(), Option::<PromiseId>::None),
        ),
    )
    .await??;

    assert_eq!(via, "err:reentrant-call");
    assert!(
        evidence.session_requests.load(Ordering::SeqCst) >= 2,
        "both awaited calls must travel through the worker service"
    );
    assert_eq!(
        started(&executor, &a, "peek").await?,
        0,
        "the refused read never runs on A"
    );
    assert_eq!(
        total(&executor, &component, &a).await?,
        0,
        "A accepts a new invocation after the refusal"
    );

    drop(executor);
    Ok(())
}

/// Serial A awaits non-serial B, and B reads `peek` on A. A read of the same key that an earlier
/// call on B queued on A cannot run until A's invocation returns, so the read from A's call tree
/// does not join it: it is refused with `reentrant-call`, and the queued read runs after A's
/// invocation.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_read_from_the_call_tree_does_not_join_a_queued_read_of_the_same_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let a = HopAgent::start(&executor, &component, &context, "a", false).await?;
    let b = HopAgent::start(&executor, &component, &context, "b", true).await?;
    let release = create_release(&executor, &component, &a).await?;

    let via_key = IdempotencyKey::fresh();
    let via_params = || data_value!(b.name.clone(), Some(release.clone()));
    executor
        .invoke_agent_with_key(&component, &a.key, &via_key, "peek_via", via_params())
        .await?;
    eventually(
        "A runs peek_via",
        || started(&executor, &a, "peek_via"),
        |starts| *starts == 1,
    )
    .await?;
    let queued_key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &b.key,
            &queued_key,
            "peek_on",
            data_value!(a.name.clone()),
        )
        .await?;
    eventually(
        "the first read is queued on A",
        || pending(&executor, &a, "peek"),
        |count| *count == 1,
    )
    .await?;
    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;

    let via: String = executor
        .invoke_and_await_agent_with_key(&component, &a.key, &via_key, "peek_via", via_params())
        .await?
        .into_typed()?;
    assert_eq!(via, "err:reentrant-call");
    let queued: String = executor
        .invoke_and_await_agent_with_key(
            &component,
            &b.key,
            &queued_key,
            "peek_on",
            data_value!(a.name.clone()),
        )
        .await?
        .into_typed()?;
    assert_eq!(queued, "ok:0");
    assert_eq!(
        started(&executor, &a, "peek").await?,
        1,
        "only the queued read runs on A"
    );

    drop(executor);
    Ok(())
}
