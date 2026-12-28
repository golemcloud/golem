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

//! Invocation concurrency and custom durability scopes of the MoonBit SDK,
//! driven through the `agent-sdk-moonbit` guest on both backends. The guest also
//! exercises the invocation handles of `trigger_*` and `schedule_*`.

use crate::Tracing;
use crate::custom_durability_support::{
    AgentUnderTest, GENERATOR, HTTP_SEND, History, PartialRecoveryServer, PartialRecoveryTimeouts,
    ReleaseRoute, assert_no_revert, assert_release_recovered, assert_replay_repeats_nothing,
    assert_siblings_before_crash, assert_siblings_recovered, crash_with_one_sibling_incomplete,
    custom_starts,
};
use axum::Router;
use axum::body::Bytes;
use axum::extract::Query;
use axum::routing::{any, post};
use golem_common::model::account::AccountId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::card::{CardId, ScopeCard, parse_polymorphic_permission};
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry, PublicOplogEntryWithIndex};
use golem_common::model::{AgentStatus, IdempotencyKey, OwnedAgentId};
use golem_common::schema::{FromSchema, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{AgentResult, CALL_TIMEOUT, GATE_TIMEOUT, SETTLE_TIMEOUT, TestDsl};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{OplogRules, OplogView};
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestWorkerExecutor,
    WorkerExecutorTestDependencies, callers, start,
};
use pretty_assertions::assert_eq;
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use test_r::{define_matrix_dimension, inherit_test_dep, test, timeout};
use tokio::sync::Notify;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_moonbit")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_moonbit_gc")]
    PrecompiledComponent
);

define_matrix_dimension!(backend: PrecompiledComponent -> "agent_sdk_moonbit", "agent_sdk_moonbit_gc");

const CONSUME_BODY: &str = "http::types::response::consume-body";

/// A guest-only waiter permits exact idle and the next serial invocation can
/// wake and join it on both WebAssembly backends.
#[test]
#[timeout("2m")]
async fn moonbit_parked_task_permits_idle_and_serial_wake(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[dimension(backend)] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, component).await?;
    let key = agent_key!("MoonbitSerial", "task-idle");
    let id = test
        .executor
        .start_agent(&test.component.id, key.clone())
        .await?;

    test.executor
        .invoke_and_await_agent(&test.component, &key, "park", data_value!())
        .await?;
    test.executor
        .wait_for_status(&id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;
    test.executor
        .invoke_and_await_agent(&test.component, &key, "wake", data_value!())
        .await?;

    let oplog = test.executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    let callers: Vec<_> = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Log(log) if log.context == "task-attribution" => Some(&log.message),
            _ => None,
        })
        .collect();
    assert_eq!(
        callers.len(),
        2,
        "the background task must finish after wake"
    );
    assert_eq!(callers[0], callers[1]);
    Ok(())
}

/// The guest-only waiter does not keep a serial agent busy. Its next invocation
/// wakes the waiter, which keeps its original caller without borrowing the new
/// invocation's scope card.
#[test]
#[timeout("2m")]
async fn moonbit_parked_task_retains_invocation_attribution(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[dimension(backend)] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, component)
        .grant(
            "MoonbitSerial",
            [parse_polymorphic_permission("card(*) @ * : inspect : *")?],
        )
        .store()
        .await?;
    let test = ExecutorTest {
        context,
        executor,
        component,
    };
    let key = agent_key!("MoonbitSerial", "task-attribution");
    let id = test
        .executor
        .start_agent(&test.component.id, key.clone())
        .await?;
    let alice = AccountId::new();
    let bob = AccountId::new();
    let scope = ScopeCard {
        scope_card_id: CardId::new(),
        root_card_ids: vec![CardId::new()],
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        expires_at: None,
    };

    test.executor
        .invoke_and_await_agent_with_scope_card(
            &test.component,
            &key,
            callers::account(alice),
            &scope,
            "park",
            data_value!(),
        )
        .await?;
    test.executor
        .wait_for_status(&id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;
    let bob_scope = ScopeCard {
        scope_card_id: CardId::new(),
        root_card_ids: vec![CardId::new()],
        ..scope.clone()
    };
    test.executor
        .invoke_and_await_agent_with_scope_card(
            &test.component,
            &key,
            callers::account(bob),
            &bob_scope,
            "wake",
            data_value!(),
        )
        .await?;

    let oplog = test.executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    let records: Vec<_> = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Log(log) if log.context == "task-attribution" => Some(log),
            _ => None,
        })
        .collect();
    assert_eq!(records.len(), 2);
    assert!(
        records[0].message.contains(&alice.to_string()),
        "{:?}",
        records[0]
    );
    assert_eq!(
        records[1].message, records[0].message,
        "the resumed task must read Alice, not Bob"
    );
    let authority: Vec<_> = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Log(log) if log.context == "task-authority" => {
                Some(log.message.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        authority,
        vec!["1", "0"],
        "the returned task must not borrow Bob's attached scope card"
    );
    Ok(())
}

/// A default agent admits increment while wait is suspended on a host promise.
#[test]
#[timeout("2m")]
async fn moonbit_default_agent_overlaps_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[dimension(backend)] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, component).await?;
    let key = agent_key!("MoonbitConcurrent", "overlap");
    let id = test
        .executor
        .start_agent(&test.component.id, key.clone())
        .await?;
    let gate = test
        .executor
        .invoke_and_await_agent(&test.component, &key, "create_gate", data_value!())
        .await?
        .into_typed::<u64>()?;
    let waiting =
        test.executor
            .spawn_invoke_and_await(&test.component, &key, "wait", data_value!());
    test.executor
        .wait_for_committed_oplog(&id, GATE_TIMEOUT, "wait reached its gate", |oplog| {
            oplog.iter().any(|entry| {
                matches!(&entry.entry,
            PublicOplogEntry::Log(log) if log.context == "concurrency" && log.message == "waiting")
            })
        })
        .await?;
    let rejected = test
        .executor
        .invoke_and_await_agent(&test.component, &key, "reject_foreign_spawn", data_value!())
        .await?
        .into_typed::<bool>()?;
    assert!(
        rejected,
        "a live context belongs to its original component task"
    );
    let incremented = test
        .executor
        .invoke_and_await_agent(&test.component, &key, "increment", data_value!())
        .await?
        .into_typed::<i32>()?;
    assert_eq!(incremented, 1);
    let promise = test
        .executor
        .promise_id(&id, OplogIndex::from_u64(gate))
        .await?;
    test.executor
        .complete_promise(
            &test.component.environment_id,
            &promise,
            b"released".to_vec(),
        )
        .await?;
    let completed = waiting.await??.into_typed::<i32>()?;

    assert_eq!(completed, 2);
    Ok(())
}

/// Rebuilding the executor with two invocations waiting must reconstruct both
/// tasks. Looking up their results again must not repeat either mutation.
#[test]
#[timeout("2m")]
async fn moonbit_overlapping_invocations_survive_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[dimension(backend)] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, component).await?;
    let key = agent_key!("MoonbitConcurrent", "restart-overlap");
    let id = test
        .executor
        .start_agent(&test.component.id, key.clone())
        .await?;
    let first_gate = test
        .executor
        .invoke_and_await_agent(&test.component, &key, "create_gate", data_value!())
        .await?
        .into_typed::<u64>()?;
    let first = IdempotencyKey::fresh();
    let second = IdempotencyKey::fresh();
    test.executor
        .invoke_agent_with_key(&test.component, &key, &first, "wait", data_value!())
        .await?;
    test.executor
        .wait_for_committed_oplog(
            &id,
            GATE_TIMEOUT,
            "the first invocation captured its gate",
            |oplog| oplog.iter().any(|entry| {
                matches!(&entry.entry,
                    PublicOplogEntry::Log(log) if log.context == "concurrency" && log.message == "waiting")
            }),
        )
        .await?;
    let second_gate = test
        .executor
        .invoke_and_await_agent(&test.component, &key, "create_gate", data_value!())
        .await?
        .into_typed::<u64>()?;
    test.executor
        .invoke_agent_with_key(&test.component, &key, &second, "wait", data_value!())
        .await?;
    test.executor
        .wait_for_committed_oplog(
            &id,
            GATE_TIMEOUT,
            "both invocations reached their gate",
            |oplog| {
                oplog
                    .iter()
                    .filter(|entry| {
                        matches!(&entry.entry,
            PublicOplogEntry::Log(log) if log.context == "concurrency" && log.message == "waiting")
                    })
                    .count()
                    == 2
            },
        )
        .await?;

    let executor = test.executor.restart(Teardown::Drop).await?;
    // Complete in the opposite order to admission. Each key must keep its own result.
    for (invocation, gate, expected) in [(&second, second_gate, 1), (&first, first_gate, 2)] {
        let promise = executor.promise_id(&id, OplogIndex::from_u64(gate)).await?;
        executor
            .complete_promise(
                &test.component.environment_id,
                &promise,
                b"released".to_vec(),
            )
            .await?;
        let value = executor
            .invoke_and_await_agent_with_key(
                &test.component,
                &key,
                invocation,
                "wait",
                data_value!(),
            )
            .await?
            .into_typed::<i32>()?;
        assert_eq!(value, expected, "the result belongs to its invocation key");
    }
    for (invocation, expected) in [(&first, 2), (&second, 1)] {
        let value = executor
            .invoke_and_await_agent_with_key(
                &test.component,
                &key,
                invocation,
                "wait",
                data_value!(),
            )
            .await?
            .into_typed::<i32>()?;
        assert_eq!(value, expected, "observing the key preserves its result");
    }
    let next = executor
        .invoke_and_await_agent(&test.component, &key, "increment", data_value!())
        .await?
        .into_typed::<i32>()?;
    assert_eq!(
        next, 3,
        "each recovered invocation mutates the counter once"
    );
    let oplog = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    assert_eq!(oplog.method_starts("wait").len(), 2);
    OplogRules::of(&oplog)
        .settled_history(|shape| shape)
        .check();
    Ok(())
}

/// A checked callback error after the result must not be swallowed by the task group.
#[test]
#[timeout("2m")]
async fn moonbit_raised_background_error_is_visible(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[dimension(backend)] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, component).await?;
    let key = agent_key!("MoonbitConcurrent", "background-error");
    let id = test
        .executor
        .start_agent(&test.component.id, key.clone())
        .await?;
    let gate = test
        .executor
        .invoke_and_await_agent(&test.component, &key, "create_gate", data_value!())
        .await?
        .into_typed::<u64>()?;
    let invocation = IdempotencyKey::fresh();
    let result = test
        .executor
        .invoke_and_await_agent_with_key(
            &test.component,
            &key,
            &invocation,
            "background_failure",
            data_value!(),
        )
        .await?;
    assert_eq!(result.background_failure(), None);
    assert_eq!(result.into_typed::<i32>()?, 42);

    let promise = test
        .executor
        .promise_id(&id, OplogIndex::from_u64(gate))
        .await?;
    test.executor
        .complete_promise(&test.component.environment_id, &promise, b"raise".to_vec())
        .await?;
    test.executor
        .wait_for_status(&id, AgentStatus::Failed, SETTLE_TIMEOUT)
        .await?;
    let result = test
        .executor
        .invoke_and_await_agent_with_key(
            &test.component,
            &key,
            &invocation,
            "background_failure",
            data_value!(),
        )
        .await?;
    assert!(
        result.background_failure().is_some(),
        "the callback error reaches the host"
    );
    assert_eq!(
        result.into_typed::<i32>()?,
        42,
        "the recorded result stays available"
    );
    Ok(())
}

/// A cancellation request after the result reaches only that invocation's
/// background task, even while another invocation has its own waiter.
#[test]
#[timeout("2m")]
async fn moonbit_background_cancellation_is_per_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[dimension(backend)] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, component).await?;
    let key = agent_key!("MoonbitConcurrent", "background-cancellation");
    let id = test
        .executor
        .start_agent(&test.component.id, key.clone())
        .await?;
    test.executor
        .invoke_and_await_agent(&test.component, &key, "create_gate", data_value!())
        .await?;
    let alice = IdempotencyKey::fresh();
    let bob = IdempotencyKey::fresh();
    test.executor
        .invoke_and_await_agent_with_key(
            &test.component,
            &key,
            &alice,
            "background",
            data_value!("Alice"),
        )
        .await?;
    test.executor
        .invoke_and_await_agent_with_key(
            &test.component,
            &key,
            &bob,
            "background",
            data_value!("Bob"),
        )
        .await?;
    let alice = test
        .executor
        .external_invocation_key(&id.agent_id, &alice, "background")
        .await?;
    let bob = test
        .executor
        .external_invocation_key(&id.agent_id, &bob, "background")
        .await?;

    assert!(test.executor.cancel_invocation(&id, &alice).await?);
    let first = test.executor.wait_for_oplog(&id, GATE_TIMEOUT, "Alice's background cancellation", |oplog| {
        oplog.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::Log(log) if log.context == "background-cancelled" && log.message == "Alice"))
    }).await?;
    assert!(!first.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::Log(log) if log.context == "background-cancelled" && log.message == "Bob")));
    assert!(test.executor.cancel_invocation(&id, &bob).await?);
    let settled = test.executor.wait_for_oplog(&id, GATE_TIMEOUT, "Bob's background cancellation", |oplog| {
        oplog.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::Log(log) if log.context == "background-cancelled" && log.message == "Bob"))
    }).await?;
    let cancelled: Vec<_> = settled
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Log(log) if log.context == "background-cancelled" => {
                Some(log.message.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(cancelled, vec!["Alice", "Bob"]);
    Ok(())
}

#[derive(Deserialize)]
struct Params {
    payload: String,
}

/// A warmed-up `CustomDurability` agent that reaches the test's server through `PORT`.
struct Fixture {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
}

impl Fixture {
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        agent_sdk_moonbit: &PrecompiledComponent,
        name: &str,
        env: HashMap<String, String>,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_sdk_moonbit)
            .store()
            .await?;
        let agent_id = agent_key!("CustomDurability", name);
        let worker_id = executor
            .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
            .await?;
        executor
            .invoke_and_await_agent(&component, &agent_id, "warmup", data_value!())
            .await?;
        Ok(Self {
            executor,
            component,
            agent_id,
            worker_id,
        })
    }

    fn agent(&self) -> AgentUnderTest<'_> {
        AgentUnderTest {
            executor: &self.executor,
            component: &self.component,
            agent_id: &self.agent_id,
            worker_id: &self.worker_id,
        }
    }

    async fn invoke_strings(&self, method: &str) -> anyhow::Result<Vec<String>> {
        self.executor
            .invoke_and_await_agent(&self.component, &self.agent_id, method, data_value!())
            .await?
            .into_typed::<Vec<String>>()
    }

    async fn oplog(&self) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        self.executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await
    }

    /// Crashes the agent, recovers it through the next invocation, and checks that replay
    /// repeats no recorded effect.
    async fn assert_replay_repeats_nothing(&self, history: &History) -> anyhow::Result<()> {
        let after = assert_replay_repeats_nothing(&self.agent(), history, data_value!("after"))
            .await?
            .into_typed::<String>()?;
        assert_eq!(after, "after");
        Ok(())
    }
}

fn recording_route(history: &History) -> Router {
    let history = history.clone();
    Router::new().route(
        "/callback",
        any(move |Query(params): Query<Params>| {
            let history = history.clone();
            async move {
                history.lock().unwrap().push(params.payload.clone());
                params.payload
            }
        }),
    )
}

fn anchor(oplog: &[PublicOplogEntryWithIndex], method: &str) -> OplogIndex {
    oplog
        .method_starts(method)
        .first()
        .unwrap_or_else(|| panic!("agent invocation {method}"))
        .oplog_index
}

/// Effects of `function_name` that a custom scope owns as observations.
fn owned(
    oplog: &[PublicOplogEntryWithIndex],
    function_name: &str,
    owner: OplogIndex,
) -> Vec<OplogIndex> {
    oplog
        .owned_starts(owner)
        .into_iter()
        .filter(|entry| {
            matches!(&entry.entry,
            PublicOplogEntry::Start(params) if params.function_name == function_name
                && params.invocation_id.is_none())
        })
        .map(|entry| entry.oplog_index)
        .collect()
}

/// Effects of `function_name` that run at the root of the agent invocation.
fn root(
    oplog: &[PublicOplogEntryWithIndex],
    function_name: &str,
    anchor: OplogIndex,
) -> Vec<OplogIndex> {
    oplog
        .starts_of(function_name)
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.invocation_id.is_some_and(|id| id.anchor == anchor) =>
            {
                assert_eq!(params.observational_owner, None);
                assert_eq!(params.parent_start_index, None);
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect()
}

fn ends(oplog: &[PublicOplogEntryWithIndex], start: OplogIndex) -> usize {
    oplog.call(start).ends.len()
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn moonbit_custom_scopes_stay_with_their_coroutines(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[dimension(backend)] agent_sdk_moonbit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let history = History::default();
    let slow_recorded = Arc::new(Notify::new());
    let fast_recorded = Arc::new(Notify::new());
    let root_recorded = Arc::new(Notify::new());
    let route_history = history.clone();
    // Initiation order is slow, fast, root. Completion order is fast, root, slow: the root
    // call runs while the slow scope waits.
    let route = Router::new().route(
        "/callback",
        any(move |Query(params): Query<Params>| {
            let history = route_history.clone();
            let slow_recorded = slow_recorded.clone();
            let fast_recorded = fast_recorded.clone();
            let root_recorded = root_recorded.clone();
            async move {
                match params.payload.as_str() {
                    "slow" => {
                        history.lock().unwrap().push(params.payload.clone());
                        slow_recorded.notify_one();
                        root_recorded.notified().await;
                    }
                    "fast" => {
                        slow_recorded.notified().await;
                        history.lock().unwrap().push(params.payload.clone());
                        fast_recorded.notify_one();
                    }
                    "root" => {
                        fast_recorded.notified().await;
                        history.lock().unwrap().push(params.payload.clone());
                        root_recorded.notify_one();
                    }
                    _ => history.lock().unwrap().push(params.payload.clone()),
                }
                params.payload
            }
        }),
    );
    let server = LocalHttpServer::serve(route).await?;
    let fixture = Fixture::start(
        last_unique_id,
        deps,
        agent_sdk_moonbit,
        "concurrent-siblings",
        server.env(),
    )
    .await?;

    assert_eq!(
        fixture.invoke_strings("concurrent").await?,
        vec!["slow", "fast", "root"]
    );
    assert_eq!(*history.lock().unwrap(), vec!["slow", "fast", "root"]);

    let oplog = fixture.oplog().await?;
    let anchor = anchor(&oplog, "concurrent");
    let siblings = custom_starts(&oplog, GENERATOR, anchor);
    assert_eq!(
        siblings
            .iter()
            .map(|sibling| sibling.ordinal)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
    for sibling in &siblings {
        assert_eq!(sibling.parent, None, "identical siblings are not nested");
        assert_eq!(ends(&oplog, sibling.index), 1);
        assert_eq!(
            owned(&oplog, HTTP_SEND, sibling.index).len(),
            1,
            "each sibling owns its own send"
        );
        assert_eq!(owned(&oplog, CONSUME_BODY, sibling.index).len(), 1);
    }
    assert_eq!(
        root(&oplog, HTTP_SEND, anchor).len(),
        1,
        "the root call made while a sibling scope waits belongs to no scope"
    );
    assert_eq!(root(&oplog, CONSUME_BODY, anchor).len(), 1);

    fixture.assert_replay_repeats_nothing(&history).await?;
    drop(server);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn moonbit_nested_custom_scopes_keep_their_parent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_moonbit")] agent_sdk_moonbit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let history = History::default();
    let server = LocalHttpServer::serve(recording_route(&history)).await?;
    let fixture = Fixture::start(
        last_unique_id,
        deps,
        agent_sdk_moonbit,
        "nested",
        server.env(),
    )
    .await?;

    assert_eq!(
        fixture.invoke_strings("nested").await?,
        vec!["nested+parent-own", "root-sibling"]
    );

    let oplog = fixture.oplog().await?;
    let anchor = anchor(&oplog, "nested");
    let outer = custom_starts(&oplog, "golem-it::test-generator-parent", anchor);
    assert_eq!(outer.len(), 1);
    let outer_start = outer[0].index;
    assert_eq!(outer[0].parent, None);
    assert!(custom_starts(&oplog, GENERATOR, anchor).is_empty());
    // A nested custom invocation is identified relative to its parent's Start.
    let inner = custom_starts(&oplog, GENERATOR, outer_start);
    assert_eq!(inner.len(), 1);
    assert_eq!(inner[0].ordinal, 0);
    assert_eq!(
        inner[0].parent,
        Some(outer_start),
        "the inner scope is nested"
    );
    assert_eq!(owned(&oplog, HTTP_SEND, inner[0].index).len(), 1);
    assert_eq!(owned(&oplog, CONSUME_BODY, inner[0].index).len(), 1);
    assert_eq!(
        owned(&oplog, HTTP_SEND, outer_start).len(),
        1,
        "the parent owns its own effect"
    );
    assert_eq!(root(&oplog, HTTP_SEND, anchor).len(), 1);

    fixture.assert_replay_repeats_nothing(&history).await?;
    drop(server);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn moonbit_custom_scopes_recover_with_one_completed_and_one_suspended_sibling(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[dimension(backend)] agent_sdk_moonbit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let server = PartialRecoveryServer::start(ReleaseRoute::Path { record: None }).await?;
    let fixture = Fixture::start(
        last_unique_id,
        deps,
        agent_sdk_moonbit,
        "partial-recovery",
        server.env(),
    )
    .await?;

    let recovery = crash_with_one_sibling_incomplete(
        &fixture.agent(),
        &server,
        "first_finishes",
        data_value!(),
        PartialRecoveryTimeouts {
            gate: CALL_TIMEOUT,
            join: None,
        },
    )
    .await?;

    let before = &recovery.before;
    let anchor = recovery.anchor;
    let siblings: Vec<_> = custom_starts(before, GENERATOR, anchor)
        .into_iter()
        .map(|sibling| {
            assert_eq!(sibling.parent, None);
            (sibling.index, sibling.ordinal)
        })
        .collect();
    assert_eq!(
        siblings
            .iter()
            .map(|(_, ordinal)| *ordinal)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
    assert_siblings_before_crash(before, siblings[0].0, siblings[1].0);
    let release = root(before, HTTP_SEND, anchor);
    assert_eq!(release.len(), 1, "the release request started at the root");
    assert_eq!(ends(before, release[0]), 0);

    assert_eq!(
        recovery.result?.into_typed::<Vec<String>>()?,
        vec!["first", "second"]
    );
    assert_eq!(server.count("first"), 1);
    assert_eq!(
        server.count("second"),
        2,
        "only the incomplete sibling runs again"
    );
    let recovered = &recovery.recovered;
    let recovered_siblings: Vec<_> = custom_starts(recovered, GENERATOR, anchor)
        .into_iter()
        .map(|sibling| (sibling.index, sibling.ordinal))
        .collect();
    assert_eq!(
        recovered_siblings, siblings,
        "recovery keeps both identities"
    );
    let sibling_starts: Vec<_> = siblings.iter().map(|(start, _)| *start).collect();
    assert_siblings_recovered(recovered, &sibling_starts, |sibling| {
        owned(recovered, HTTP_SEND, sibling).len()
    });
    assert_no_revert(
        recovered,
        "call-local recovery must not roll back sibling history",
    );
    assert_release_recovered(
        recovered,
        &release,
        &root(recovered, HTTP_SEND, anchor),
        release[0],
    );
    drop(server);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn moonbit_custom_scopes_clean_up_after_failure_and_cancellation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_moonbit")] agent_sdk_moonbit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let history = History::default();
    let hang_recorded = Arc::new(Notify::new());
    let route_history = history.clone();
    let route = Router::new().route(
        "/callback",
        any(move |Query(params): Query<Params>| {
            let history = route_history.clone();
            let hang_recorded = hang_recorded.clone();
            async move {
                match params.payload.as_str() {
                    "hang" => {
                        history.lock().unwrap().push(params.payload.clone());
                        hang_recorded.notify_one();
                        std::future::pending::<()>().await;
                    }
                    "trigger" => {
                        hang_recorded.notified().await;
                        history.lock().unwrap().push(params.payload.clone());
                    }
                    _ => history.lock().unwrap().push(params.payload.clone()),
                }
                params.payload
            }
        }),
    );
    let server = LocalHttpServer::serve(route).await?;
    let fixture = Fixture::start(
        last_unique_id,
        deps,
        agent_sdk_moonbit,
        "failures",
        server.env(),
    )
    .await?;

    assert_eq!(
        fixture.invoke_strings("failures").await?,
        vec!["caught", "cancelled", "after-failures"]
    );
    assert_eq!(
        *history.lock().unwrap(),
        vec!["fail-body", "hang", "trigger", "after-failures"]
    );

    let oplog = fixture.oplog().await?;
    let anchor = anchor(&oplog, "failures");
    let failing = custom_starts(&oplog, "golem-it::test-failing", anchor);
    assert_eq!(failing.len(), 1);
    assert_eq!(
        ends(&oplog, failing[0].index),
        0,
        "a failed body is not finished"
    );
    assert_eq!(owned(&oplog, HTTP_SEND, failing[0].index).len(), 1);
    let cancelled = custom_starts(&oplog, GENERATOR, anchor);
    assert_eq!(cancelled.len(), 1);
    assert_eq!(
        ends(&oplog, cancelled[0].index),
        0,
        "a cancelled body is not finished"
    );
    assert_eq!(owned(&oplog, HTTP_SEND, cancelled[0].index).len(), 1);
    assert_eq!(
        root(&oplog, HTTP_SEND, anchor).len(),
        2,
        "the failing sibling and the call after both scopes belong to no scope"
    );
    drop(server);
    Ok(())
}

/// A task that outlives the body of a scope fails the scope with a catchable error. The scope
/// cancels the task, records no `End`, and the agent invocation continues at the root.
async fn assert_outlived_scope_is_caught(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_sdk_moonbit: &PrecompiledComponent,
    method: &str,
    function_name: &str,
    after: &str,
) -> anyhow::Result<()> {
    let history = History::default();
    let server = LocalHttpServer::serve(recording_route(&history)).await?;
    let fixture = Fixture::start(
        last_unique_id,
        deps,
        agent_sdk_moonbit,
        method,
        server.env(),
    )
    .await?;

    assert_eq!(
        fixture.invoke_strings(method).await?,
        vec!["task-outlived-scope", after]
    );
    assert_eq!(
        *history.lock().unwrap(),
        vec![after],
        "the scope cancels the task before it makes its call"
    );
    let oplog = fixture.oplog().await?;
    let anchor = anchor(&oplog, method);
    let scope = custom_starts(&oplog, function_name, anchor);
    assert_eq!(scope.len(), 1);
    assert_eq!(
        ends(&oplog, scope[0].index),
        0,
        "the failed scope is not finished"
    );
    assert_eq!(owned(&oplog, HTTP_SEND, scope[0].index).len(), 0);
    assert_eq!(root(&oplog, HTTP_SEND, anchor).len(), 1);

    fixture.assert_replay_repeats_nothing(&history).await?;
    drop(server);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn moonbit_custom_scope_rejects_escaped_tasks(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_moonbit")] agent_sdk_moonbit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_outlived_scope_is_caught(
        last_unique_id,
        deps,
        agent_sdk_moonbit,
        "escaped",
        "golem-it::test-escaped",
        "after-escaped",
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn moonbit_synchronous_custom_scope_rejects_spawned_tasks(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_moonbit")] agent_sdk_moonbit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_outlived_scope_is_caught(
        last_unique_id,
        deps,
        agent_sdk_moonbit,
        "sync_spawn",
        "golem-it::test-sync-spawn",
        "after-sync-spawn",
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn moonbit_failed_custom_scope_returns_before_its_future_producer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_moonbit")] agent_sdk_moonbit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let history = History::default();
    let server = LocalHttpServer::serve(recording_route(&history)).await?;
    let fixture = Fixture::start(
        last_unique_id,
        deps,
        agent_sdk_moonbit,
        "failed-future-producer",
        server.env(),
    )
    .await?;

    assert_eq!(
        fixture.invoke_strings("failed_future_producer").await?,
        vec!["caught", "after-failed-trailers"],
        "the failure reaches the caller while the trailers producer still waits"
    );
    assert_eq!(
        *history.lock().unwrap(),
        vec!["fail-trailers", "after-failed-trailers"]
    );
    let oplog = fixture.oplog().await?;
    let anchor = anchor(&oplog, "failed_future_producer");
    let scope = custom_starts(&oplog, "golem-it::test-failed-trailers", anchor);
    assert_eq!(scope.len(), 1);
    assert_eq!(
        ends(&oplog, scope[0].index),
        0,
        "a failed body is not finished"
    );
    assert_eq!(owned(&oplog, HTTP_SEND, scope[0].index).len(), 1);
    assert_eq!(
        root(&oplog, HTTP_SEND, anchor).len(),
        1,
        "the call after the failure belongs to no scope"
    );

    fixture.assert_replay_repeats_nothing(&history).await?;
    drop(server);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn moonbit_custom_scope_owns_its_stream_producer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_moonbit")] agent_sdk_moonbit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let route = Router::new().route(
        "/echo",
        post(|body: Bytes| async move { String::from_utf8(body.to_vec()).unwrap() }),
    );
    let server = LocalHttpServer::serve(route).await?;
    let fixture = Fixture::start(
        last_unique_id,
        deps,
        agent_sdk_moonbit,
        "producer",
        server.env(),
    )
    .await?;

    let echoed = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.component,
            &fixture.agent_id,
            "producer",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(echoed, "streamed");

    let oplog = fixture.oplog().await?;
    let anchor = anchor(&oplog, "producer");
    let upload = custom_starts(&oplog, "golem-it::test-upload", anchor);
    assert_eq!(upload.len(), 1);
    assert_eq!(ends(&oplog, upload[0].index), 1);
    assert_eq!(owned(&oplog, HTTP_SEND, upload[0].index).len(), 1);
    let root_effects: BTreeSet<_> = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.invocation_id.is_some_and(|id| id.anchor == anchor)
                    && params.function_name != "golem-it::test-upload" =>
            {
                Some(params.function_name.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        root_effects,
        BTreeSet::new(),
        "the producer's effects stay in the scope"
    );
    drop(server);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn moonbit_custom_scope_waits_for_its_future_producer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_moonbit")] agent_sdk_moonbit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let history = History::default();
    let early_history = history.clone();
    let route = recording_route(&history).route(
        "/early",
        post(move || {
            let history = early_history.clone();
            async move {
                history.lock().unwrap().push("early".to_string());
                "early".to_string()
            }
        }),
    );
    let server = LocalHttpServer::serve(route).await?;
    let fixture = Fixture::start(
        last_unique_id,
        deps,
        agent_sdk_moonbit,
        "future-producer",
        server.env(),
    )
    .await?;

    assert_eq!(
        fixture.invoke_strings("future_producer").await?,
        vec!["early", "after-producer"]
    );

    let oplog = fixture.oplog().await?;
    let anchor = anchor(&oplog, "future_producer");
    let upload = custom_starts(&oplog, "golem-it::test-trailers", anchor);
    assert_eq!(upload.len(), 1);
    let scope = upload[0].index;
    let scope_end = oplog
        .call(scope)
        .ends
        .first()
        .map(|end| end.oplog_index)
        .expect("the scope is finished");
    let owned_sends = owned(&oplog, HTTP_SEND, scope);
    assert_eq!(
        owned_sends.len(),
        4,
        "the scope owns the request, its own call and both producer calls"
    );
    assert!(
        owned_sends.iter().all(|send| *send < scope_end),
        "the scope finishes after the producer that outlived its body"
    );
    let root_sends = root(&oplog, HTTP_SEND, anchor);
    assert_eq!(root_sends.len(), 1);
    assert!(scope_end < root_sends[0]);
    let calls = history.lock().unwrap().clone();
    // The request and the producer's first call race; the rest is ordered.
    assert_eq!(
        calls[..2].iter().collect::<BTreeSet<_>>(),
        BTreeSet::from([&"early".to_string(), &"trailer".to_string()])
    );
    assert_eq!(
        calls[2..],
        ["body-returned", "producer-after-body", "after-producer"]
    );

    fixture.assert_replay_repeats_nothing(&history).await?;
    drop(server);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn moonbit_custom_scope_cancelled_while_finishing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_moonbit")] agent_sdk_moonbit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let history = History::default();
    let server = LocalHttpServer::serve(recording_route(&history)).await?;
    let fixture = Fixture::start(
        last_unique_id,
        deps,
        agent_sdk_moonbit,
        "cancel-finish",
        server.env(),
    )
    .await?;

    assert_eq!(
        fixture.invoke_strings("cancel_finish").await?,
        vec!["during-finish", "after-finish-cancel"],
        "the sibling fails while the scope waits in finish-async"
    );
    let oplog = fixture.oplog().await?;
    let anchor = anchor(&oplog, "cancel_finish");
    let scope = custom_starts(&oplog, "golem-it::test-finish-cancelled", anchor);
    assert_eq!(scope.len(), 1);
    // The cancellation can arrive before or after the host appends the End.
    assert!(ends(&oplog, scope[0].index) <= 1);
    assert_eq!(owned(&oplog, HTTP_SEND, scope[0].index).len(), 0);
    assert_eq!(root(&oplog, HTTP_SEND, anchor).len(), 1);

    fixture.assert_replay_repeats_nothing(&history).await?;
    let oplog = fixture.oplog().await?;
    assert_eq!(
        custom_starts(&oplog, "golem-it::test-finish-cancelled", anchor).len(),
        1,
        "recovery does not start the cancelled scope again"
    );
    assert_eq!(
        ends(&oplog, scope[0].index),
        1,
        "recovery leaves the scope finished"
    );
    drop(server);
    Ok(())
}

/// What `HandleCaller::invocation_handles` observed.
#[derive(Debug, PartialEq, FromSchema)]
struct HandlesReport {
    triggered_status: String,
    cancel_completed: bool,
    rebuilt_value: i64,
    scheduled_status: String,
    cancel_scheduled: bool,
    cancelled_status: String,
    await_cancelled: String,
    value: i64,
}

/// What `HandleCaller::cancel_running` observed.
#[derive(Debug, FromSchema)]
struct CancelRunningReport {
    running_status: String,
    cancel_running: String,
}

const HANDLES_REPORT_FIELDS: usize = 8;
const CANCEL_RUNNING_REPORT_FIELDS: usize = 2;

/// Decodes a guest report record that must have exactly `field_count` fields, as the
/// record's full field list is part of the report.
fn into_report<T: FromSchema>(result: AgentResult, field_count: usize) -> anyhow::Result<T> {
    let Some(SchemaValue::Record { fields }) = result.value() else {
        panic!("expected a report record: {result:?}");
    };
    assert_eq!(
        fields.len(),
        field_count,
        "the report record has exactly the expected fields: {fields:?}"
    );
    result.into_typed()
}

/// The MoonBit SDK's invocation handles: a triggered invocation completes and can no
/// longer be cancelled, a handle rebuilt with `get_value_invocation` awaits the same typed
/// result, and an invocation scheduled an hour ahead is cancelled before it starts, so
/// awaiting it raises `RpcError::Cancelled` and the counter never sees the scheduled addition.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn moonbit_invocation_handles(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[dimension(backend)] agent_sdk_moonbit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_moonbit)
        .store()
        .await?;
    let caller_id = agent_key!("HandleCaller", "moonbit-invocation-handles");
    let caller = executor
        .start_agent_with(&component.id, caller_id.clone(), HashMap::new(), Vec::new())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "invocation_handles",
            data_value!("moonbit-invocation-handles-target"),
        )
        .await?;
    executor.check_oplog_is_queryable(&caller).await?;

    assert_eq!(
        into_report::<HandlesReport>(result, HANDLES_REPORT_FIELDS)?,
        HandlesReport {
            triggered_status: "completed".to_string(),
            cancel_completed: false,
            rebuilt_value: 3,
            scheduled_status: "scheduled".to_string(),
            cancel_scheduled: true,
            cancelled_status: "cancelled".to_string(),
            await_cancelled: "cancelled".to_string(),
            value: 3,
        }
    );

    // The cancelled addition of 100 never ran on the target.
    let target_id = agent_key!("HandleTarget", "moonbit-invocation-handles-target");
    let value = executor
        .invoke_and_await_agent(&component, &target_id, "value", data_value!())
        .await?
        .into_typed::<i64>()?;
    assert_eq!(value, 3, "only the triggered addition ran");
    Ok(())
}

/// Cancelling an invocation that has already started records its cancel request, and the
/// invocation, which ignores the request, keeps running: it returns once its gate promise is
/// completed.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn moonbit_invocation_handle_requests_the_cancel_of_a_running_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[dimension(backend)] agent_sdk_moonbit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_moonbit)
        .store()
        .await?;

    let target_id = agent_key!("HandleTarget", "moonbit-cancel-running-target");
    let target = executor
        .start_agent_with(&component.id, target_id.clone(), HashMap::new(), Vec::new())
        .await?;
    let oplog_idx = executor
        .invoke_and_await_agent(&component, &target_id, "create_gate", data_value!())
        .await?
        .into_typed::<u64>()?;

    let caller_id = agent_key!("HandleCaller", "moonbit-cancel-running-caller");
    let caller = executor
        .start_agent_with(&component.id, caller_id.clone(), HashMap::new(), Vec::new())
        .await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "cancel_running",
            data_value!("moonbit-cancel-running-target"),
        )
        .await?;
    executor.check_oplog_is_queryable(&caller).await?;
    let report: CancelRunningReport = into_report(result, CANCEL_RUNNING_REPORT_FIELDS)?;

    assert!(
        report.running_status == "running" || report.running_status == "waiting",
        "the wait should have started: {}",
        report.running_status
    );
    assert_eq!(report.cancel_running, "requested");

    // The ignored cancel request left the wait running: completing its gate lets it finish,
    // and the target runs its next invocation only after that.
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor
                .promise_id(&target, OplogIndex::from_u64(oplog_idx))
                .await?,
            b"open".to_vec(),
        )
        .await?;
    let value = executor
        .invoke_and_await_agent(&component, &target_id, "value", data_value!())
        .await?
        .into_typed::<i64>()?;
    assert_eq!(value, 0);
    executor.check_oplog_is_queryable(&target).await?;
    Ok(())
}
