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

use anyhow::{Context, ensure};
use golem_client::model::ComponentDto;
use golem_common::model::agent::{AgentTypeName, OwnedAgentId, ParsedAgentKey};
use golem_common::model::oplog::OplogIndex;
use golem_common::model::oplog::{PublicAgentInvocation, PublicOplogEntry};
use golem_common::model::{PromiseId, RoutingTable};
use golem_common::{agent_key, data_value};
use golem_service_support::tracing::{TracingConfig, init_tracing_with_default_debug_env_filter};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{
    DbType, EnvBasedTestDependencies, EnvBasedTestDependenciesConfig, TestDependencies,
    WorkerExecutorClusterControlDispatch, WorkerExecutorClusterControlStub,
};
use golem_test_framework::dsl::{AgentResult, TestDsl, TestDslExtended, poll_until, within};
use golem_test_framework::oplog::OplogView;
use integration_tests::agents::{agent_type_id, cross_executor_agents, keyed_agent_id};
use std::time::Duration;
use test_r::{test, test_dep, timeout};

test_r::enable!();

/// How long a test waits for the routing table, a child's counter or the overlapping calls.
const WAIT: Duration = Duration::from_secs(60);
/// How long a test waits for a kept handle's call to advance the live child's counter.
const COUNTER_TIMEOUT: Duration = Duration::from_secs(30);
/// How often a test reads the routing table, a child's counter or an oplog.
const POLL: Duration = Duration::from_millis(50);

#[test_dep(scope = Hosted, worker = both(WorkerExecutorClusterControl))]
async fn dependencies() -> EnvBasedTestDependencies {
    init_tracing_with_default_debug_env_filter(
        &TracingConfig::test_pretty_without_time("pinned-rpc").with_env_overrides(),
    );
    EnvBasedTestDependencies::new(EnvBasedTestDependenciesConfig {
        worker_executor_cluster_size: 2,
        db_type: DbType::Postgres,
        ..EnvBasedTestDependenciesConfig::new()
    })
    .await
    .expect("pinned RPC dependencies")
}

async fn assert_remote(
    deps: &EnvBasedTestDependencies,
    caller: &OwnedAgentId,
    child: &OwnedAgentId,
) -> anyhow::Result<()> {
    let routing = deps.shard_manager().get_routing_table().await?;
    ensure!(routing.all().len() == 2, "expected two executor owners");
    let caller_pod = routing.lookup(&caller.agent_id).context("caller owner")?;
    let child_pod = routing.lookup(&child.agent_id).context("child owner")?;
    ensure!(
        caller_pod != child_pod,
        "the kept handle must cross executors"
    );
    Ok(())
}

/// Reads the routing table until it has two executor owners.
async fn two_owner_routing(deps: &EnvBasedTestDependencies) -> anyhow::Result<RoutingTable> {
    poll_until(WAIT, POLL, "two executor owners", || async {
        let routing = deps.shard_manager().get_routing_table().await?;
        let owners = routing.all().len();
        Ok(if owners == 2 {
            Ok(routing)
        } else {
            Err(format!("{owners} owners"))
        })
    })
    .await
}

/// A `GolemHostApi` caller and a `StreamingRpcTarget` child on different executors, both
/// started. The caller keeps an RPC handle to the child after `keep`.
struct KeptHandleFixture {
    user: TestUserContext<EnvBasedTestDependencies>,
    caller_component: ComponentDto,
    child_component: ComponentDto,
    caller: ParsedAgentKey,
    child: ParsedAgentKey,
    child_name: String,
    caller_id: OwnedAgentId,
    child_id: OwnedAgentId,
}

impl KeptHandleFixture {
    async fn new(deps: &EnvBasedTestDependencies, recreate: bool) -> anyhow::Result<Self> {
        let user = deps.user().await?;
        let (_, env) = user.app_and_env().await?;
        let caller_component = user
            .component(&env.id, "golem_it_host_api_tests_release")
            .name("golem-it:host-api-tests")
            .unique()
            .store()
            .await?;
        let child_component = user
            .component(&env.id, "golem_it_agent_rpc_rust_release")
            .name("golem-it:agent-rpc-rust")
            .unique()
            .store()
            .await?;
        let caller_type = agent_type_id(
            &user,
            &caller_component,
            &AgentTypeName("GolemHostApi".into()),
        )
        .await?;
        let child_type = agent_type_id(
            &user,
            &child_component,
            &AgentTypeName("StreamingRpcTarget".into()),
        )
        .await?;
        let routing = two_owner_routing(deps).await?;

        let (caller, child, child_name) = (0..10_000)
            .find_map(|index| {
                let caller = agent_key!("GolemHostApi", format!("kept-remote-{recreate}-{index}"));
                let child_name = format!("kept-remote-child-{recreate}-{index}");
                let child = agent_key!("StreamingRpcTarget", child_name.clone());
                let caller_id = keyed_agent_id(&caller_component, caller_type, &caller).ok()?;
                let child_id = keyed_agent_id(&child_component, child_type, &child).ok()?;
                (routing.lookup(&caller_id.agent_id)? != routing.lookup(&child_id.agent_id)?)
                    .then_some((caller, child, child_name))
            })
            .context("no caller and child on different executors")?;
        let caller_id = user
            .start_agent(&caller_component.id, caller.clone())
            .await?;
        let child_id = user.start_agent(&child_component.id, child.clone()).await?;
        assert_remote(deps, &caller_id, &child_id).await?;
        Ok(Self {
            user,
            caller_component,
            child_component,
            caller,
            child,
            child_name,
            caller_id,
            child_id,
        })
    }

    /// Invokes the caller's `method`, which applies the kept handle to the child's
    /// `target_method`.
    async fn call(&self, method: &str, target_method: &str) -> anyhow::Result<AgentResult> {
        self.user
            .invoke_and_await_agent(
                &self.caller_component,
                &self.caller,
                method,
                data_value!(target_method),
            )
            .await
    }

    /// The `u64` that the child's `method` returns.
    async fn child_u64(&self, method: &str) -> anyhow::Result<u64> {
        self.user
            .invoke_and_await_agent(&self.child_component, &self.child, method, data_value!())
            .await?
            .into_typed::<u64>()
    }

    /// The caller keeps a handle to the child, and every handle operation reaches the live
    /// child. The scheduled call stays pending on the child.
    async fn use_live_handle(&self, deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
        let kept = self
            .user
            .invoke_and_await_agent(
                &self.caller_component,
                &self.caller,
                "keep_agent_rpc",
                data_value!(
                    "StreamingRpcTarget",
                    self.child_name.clone(),
                    "increment_scalar"
                ),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert_eq!(kept, Ok(()));
        let stream = self
            .call(
                "kept_agent_rpc_invoke_and_await_u64_stream_result",
                "increment_stream",
            )
            .await?
            .into_typed::<Result<Vec<u64>, String>>()?;
        assert_eq!(stream, Ok(vec![2]));
        for (method, expected) in [
            ("kept_agent_rpc_invoke_and_await_result", 3),
            ("kept_agent_rpc_trigger_result", 4),
        ] {
            assert_remote(deps, &self.caller_id, &self.child_id).await?;
            let result = self
                .call(method, "increment_scalar")
                .await?
                .into_typed::<Result<(), String>>()?;
            assert_eq!(result, Ok(()), "{method} must reach the live child");
            let what = format!("{method} to advance the live child's counter");
            within(
                COUNTER_TIMEOUT,
                &what,
                poll_until(COUNTER_TIMEOUT, POLL, &what, || async {
                    let value = self.child_u64("scalar_value").await?;
                    Ok(if value == expected {
                        Ok(())
                    } else {
                        Err(format!("counter {value}"))
                    })
                }),
            )
            .await??;
        }
        let scheduled = self
            .call("kept_agent_rpc_schedule_result", "increment_scalar")
            .await?
            .into_typed::<Result<(), String>>()?;
        assert_eq!(scheduled, Ok(()), "a live kept handle must schedule work");
        assert_eq!(
            self.user
                .get_worker_metadata(&self.child_id)
                .await?
                .pending_invocation_count,
            1
        );
        Ok(())
    }

    /// The error that the stale handle's `method` returns to the caller.
    async fn stale_call_error(&self, method: &str) -> anyhow::Result<String> {
        Ok(
            if method == "kept_agent_rpc_invoke_and_await_u64_stream_result" {
                self.call(method, "increment_stream")
                    .await?
                    .into_typed::<Result<Vec<u64>, String>>()?
                    .expect_err("stale stream handle")
            } else {
                self.call(method, "increment_scalar")
                    .await?
                    .into_typed::<Result<(), String>>()?
                    .expect_err("stale scalar handle")
            },
        )
    }

    /// A stale schedule returns the not-found RPC error to the caller. The schedule validates
    /// its target as trigger does, so a stale handle is a permanent refusal that reaches the
    /// guest instead of trapping its invocation.
    async fn assert_stale_schedule_fails(&self) -> anyhow::Result<()> {
        let error = self
            .call("kept_agent_rpc_schedule_result", "increment_scalar")
            .await?
            .into_typed::<Result<(), String>>()?
            .expect_err("a stale schedule must fail");
        assert!(
            error.starts_with("RpcError::NotFound("),
            "stale schedule: {error}"
        );
        Ok(())
    }
}

const STALE_HANDLE_METHODS: [&str; 3] = [
    "kept_agent_rpc_invoke_and_await_result",
    "kept_agent_rpc_trigger_result",
    "kept_agent_rpc_invoke_and_await_u64_stream_result",
];

#[test]
#[timeout("4m")]
async fn kept_rpc_handle_never_reaches_a_deleted_remote_child(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = KeptHandleFixture::new(deps, false).await?;
    let (caller_id, child_id) = (&fixture.caller_id, &fixture.child_id);
    fixture.use_live_handle(deps).await?;
    fixture.user.delete_worker(child_id).await?;

    for method in STALE_HANDLE_METHODS {
        assert_remote(deps, caller_id, child_id).await?;
        let error = fixture.stale_call_error(method).await?;
        assert!(
            error.starts_with("RpcError::NotFound("),
            "{method}, recreate=false: {error}"
        );
        assert_remote(deps, caller_id, child_id).await?;
        assert!(
            fixture
                .user
                .get_worker_metadata_opt(child_id)
                .await?
                .is_none(),
            "{method} must not recreate the child"
        );
    }

    assert_remote(deps, caller_id, child_id).await?;
    fixture.assert_stale_schedule_fails().await?;
    assert_remote(deps, caller_id, child_id).await?;
    assert!(
        fixture
            .user
            .get_worker_metadata_opt(child_id)
            .await?
            .is_none(),
        "a stale schedule must not recreate the child"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn kept_rpc_handle_never_reaches_a_recreated_remote_child(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = KeptHandleFixture::new(deps, true).await?;
    let (caller_id, child_id) = (&fixture.caller_id, &fixture.child_id);
    let user = &fixture.user;
    fixture.use_live_handle(deps).await?;
    let original = user.get_worker_metadata(child_id).await?.fingerprint;
    user.delete_worker(child_id).await?;
    let replacement = user
        .start_agent(&fixture.child_component.id, fixture.child.clone())
        .await?;
    assert_eq!(&replacement, child_id);
    assert_ne!(
        user.get_worker_metadata(child_id).await?.fingerprint,
        original
    );
    assert_eq!(fixture.child_u64("increment_scalar").await?, 1);

    for method in STALE_HANDLE_METHODS {
        assert_remote(deps, caller_id, child_id).await?;
        let error = fixture.stale_call_error(method).await?;
        assert!(
            error.starts_with("RpcError::NotFound("),
            "{method}, recreate=true: {error}"
        );
        assert_remote(deps, caller_id, child_id).await?;
        assert_eq!(
            fixture.child_u64("scalar_value").await?,
            1,
            "{method} must not reach the replacement"
        );
    }
    assert_eq!(fixture.child_u64("increment_scalar").await?, 2);

    assert_remote(deps, caller_id, child_id).await?;
    fixture.assert_stale_schedule_fails().await?;
    assert_remote(deps, caller_id, child_id).await?;
    assert_eq!(
        user.get_worker_metadata(child_id)
            .await?
            .pending_invocation_count,
        0,
        "a stale schedule must not queue work on the replacement"
    );
    assert_eq!(
        fixture.child_u64("scalar_value").await?,
        2,
        "a stale schedule must not reach the replacement"
    );
    Ok(())
}

/// Two callers on different executors call one agent that is not serial (`SharedTally`). Both
/// calls wait for the same promise, so on a serial agent the second could start only after the
/// first returned; here both start before either returns. After the promise completes, each
/// call returns once and the tally holds both amounts.
#[test]
#[timeout("4m")]
async fn calls_from_two_executors_overlap_on_a_non_serial_agent(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_sdk_rust_release")
        .name("golem-it:agent-sdk-rust")
        .unique()
        .store()
        .await?;
    let routing = two_owner_routing(deps).await?;
    let callers = cross_executor_agents(&user, &component, &routing, |index| {
        (
            agent_key!("SharedTallyCaller", format!("overlap-a-{index}")),
            agent_key!("SharedTallyCaller", format!("overlap-b-{index}")),
        )
    })
    .await?;
    let (first, second) = (callers.caller, callers.target);
    let tally = agent_key!("SharedTally", "overlap");
    let tally_id = user.start_agent(&component.id, tally.clone()).await?;
    let release = user
        .invoke_and_await_agent(&component, &tally, "create_release", data_value!())
        .await?
        .into_typed::<PromiseId>()?;

    let calls = [(first, 2u64), (second, 3u64)].map(|(caller, amount)| {
        let user = user.clone();
        let component = component.clone();
        let release = release.clone();
        tokio::spawn(async move {
            user.invoke_and_await_agent(
                &component,
                &caller,
                "add_when_released",
                data_value!("overlap", release, amount),
            )
            .await?
            .into_typed::<u64>()
        })
    });
    within(
        WAIT,
        "both calls to start while they wait for the release",
        user.wait_for_oplog(
            &tally_id,
            WAIT,
            "both calls to start while they wait for the release",
            |oplog| oplog.method_starts("add_when_released").len() == 2,
        ),
    )
    .await??;
    user.complete_promise(&env.id, &release, vec![1]).await?;

    let mut results = Vec::new();
    for call in calls {
        results.push(call.await??);
    }
    results.sort();
    assert!(
        results == [2, 5] || results == [3, 5],
        "each call adds its amount once: {results:?}"
    );
    let total = user
        .invoke_and_await_agent(&component, &tally, "total", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(total, 5);
    let oplog = user.get_oplog(&tally_id, OplogIndex::INITIAL).await?;
    let calls: Vec<_> = oplog
        .method_starts("add_when_released")
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(call) => Some(call.invocation_id),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 2, "each call starts once on the tally");
    for invocation_id in calls {
        let finished = oplog.count_of(|entry| {
            matches!(entry, PublicOplogEntry::AgentInvocationFinished(params)
                if params.invocation_id == invocation_id)
        });
        assert_eq!(finished, 1, "each call finishes once on the tally");
    }
    Ok(())
}
