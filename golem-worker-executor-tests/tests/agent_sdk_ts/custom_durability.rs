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

use crate::Tracing;
use crate::custom_durability_support::{
    AgentUnderTest, GENERATOR, HTTP_SEND, History, PartialRecoveryServer, PartialRecoveryTimeouts,
    ReleaseRoute, assert_no_revert, assert_release_recovered, assert_replay_repeats_nothing,
    assert_siblings_before_crash, assert_siblings_recovered, crash_with_one_sibling_incomplete,
    sends_owned_by,
};
use axum::Router;
use axum::extract::Query;
use axum::routing::any;
use golem_common::model::OwnedAgentId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry, PublicOplogEntryWithIndex};
use golem_common::schema::TypedSchemaValue;
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{AgentResult, CALL_TIMEOUT, TestDsl, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start,
};
use pretty_assertions::assert_eq;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::{Notify, Semaphore};
use tracing::Instrument;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_ts")]
    PrecompiledComponent
);

const GENERATOR_PARENT: &str = "golem-it::test-generator-parent";
const WAIT_FOR: &str = "clocks::monotonic-clock::wait-for";

#[derive(Deserialize)]
struct Params {
    payload: String,
}

/// Records each callback in arrival order and answers `<counter>-<payload>`, where the counter is
/// taken when the response is produced. `slow` answers only after `fast` has answered, and
/// `scoped` answers only after `outside` has arrived, so the custom body is still waiting while
/// its sibling, or the outside-scope call, runs and completes first.
struct CallbackServer {
    port: u16,
    history: History,
    _server: LocalHttpServer,
}

impl CallbackServer {
    async fn start() -> anyhow::Result<Self> {
        let history = History::default();
        let counter = Arc::new(AtomicU32::new(0));
        let fast_answered = Arc::new(Notify::new());
        let outside_arrived = Arc::new(Notify::new());

        let route_history = history.clone();
        let route = Router::new().route(
            "/callback",
            any(move |Query(params): Query<Params>| {
                let history = route_history.clone();
                let counter = counter.clone();
                let fast_answered = fast_answered.clone();
                let outside_arrived = outside_arrived.clone();
                async move {
                    history.lock().unwrap().push(params.payload.clone());
                    match params.payload.as_str() {
                        "slow" => fast_answered.notified().await,
                        "scoped" => outside_arrived.notified().await,
                        "outside" => outside_arrived.notify_one(),
                        _ => {}
                    }
                    let result = format!(
                        "{}-{}",
                        counter.fetch_add(1, Ordering::AcqRel),
                        params.payload
                    );
                    if params.payload == "fast" {
                        fast_answered.notify_one();
                    }
                    result
                }
            }),
        );
        let server = LocalHttpServer::serve(route).await?;
        Ok(Self {
            port: server.port(),
            history,
            _server: server,
        })
    }

    fn history(&self) -> Vec<String> {
        self.history.lock().unwrap().clone()
    }
}

/// A started `CustomDurabilityTs` agent.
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
        agent_sdk_ts: &PrecompiledComponent,
        name: &str,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_sdk_ts)
            .store()
            .await?;
        let agent_id = agent_key!("CustomDurabilityTs", name);
        let worker_id = executor
            .start_agent_with(&component.id, agent_id.clone(), HashMap::new(), Vec::new())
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

    async fn invoke(&self, method: &str, input: TypedSchemaValue) -> anyhow::Result<AgentResult> {
        self.executor
            .invoke_and_await_agent(&self.component, &self.agent_id, method, input)
            .await
    }

    async fn oplog(&self) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        self.executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await
    }

    /// Invokes `method` in a task of its own.
    fn spawn_invoke(
        &self,
        method: &'static str,
        input: TypedSchemaValue,
    ) -> tokio::task::JoinHandle<anyhow::Result<AgentResult>> {
        let executor = self.executor.clone();
        let component = self.component.clone();
        let agent_id = self.agent_id.clone();
        tokio::spawn(
            async move {
                executor
                    .invoke_and_await_agent(&component, &agent_id, method, input)
                    .await
            }
            .in_current_span(),
        )
    }
}

/// The position of the `AgentInvocationStarted` of `method_name`. Its index is the anchor of the
/// invocation's custom Starts.
fn invocation_start(oplog: &[PublicOplogEntryWithIndex], method_name: &str) -> usize {
    let anchor = oplog
        .method_starts(method_name)
        .first()
        .unwrap_or_else(|| panic!("no invocation of {method_name}"))
        .oplog_index;
    oplog
        .iter()
        .position(|entry| entry.oplog_index == anchor)
        .expect("the anchor is in the oplog")
}

/// The oplog entries of the single agent invocation of `method_name`, from its
/// `AgentInvocationStarted` (whose index is the invocation anchor) up to its
/// `AgentInvocationFinished`.
fn invocation_entries<'a>(
    oplog: &'a [PublicOplogEntryWithIndex],
    method_name: &str,
) -> (OplogIndex, &'a [PublicOplogEntryWithIndex]) {
    let start = invocation_start(oplog, method_name);
    let end = oplog[start..]
        .iter()
        .position(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .map(|offset| start + offset)
        .unwrap_or_else(|| panic!("{method_name} did not finish"));
    (oplog[start].oplog_index, &oplog[start..=end])
}

struct NamedCustomStart {
    index: OplogIndex,
    function_name: String,
    parent: Option<OplogIndex>,
    ordinal: u64,
}

/// The `GENERATOR` and `GENERATOR_PARENT` Starts of `entries`, root and nested, in oplog order.
/// Ordinals are local to each anchor, so a nested ordinal cannot order it against its parent.
/// Each operation must belong to the invocation at `anchor`.
fn invocation_custom_starts(
    entries: &[PublicOplogEntryWithIndex],
    anchor: OplogIndex,
) -> Vec<NamedCustomStart> {
    let mut starts: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.function_name == GENERATOR
                    || params.function_name == GENERATOR_PARENT =>
            {
                let id = params
                    .invocation_id
                    .expect("custom Start carries an invocation ID");
                // A root operation is anchored at its agent invocation, a nested one at the Start
                // of its parent.
                assert_eq!(
                    id.anchor,
                    params.parent_start_index.unwrap_or(anchor),
                    "custom Start belongs to its invocation"
                );
                Some(NamedCustomStart {
                    index: entry.oplog_index,
                    function_name: params.function_name.clone(),
                    parent: params.parent_start_index,
                    ordinal: id.ordinal,
                })
            }
            _ => None,
        })
        .collect();
    starts.sort_by_key(|start| start.index);
    starts
}

/// The indices of the Starts of `function_name` whose observational owner is `owner`.
fn starts_owned_by(
    entries: &[PublicOplogEntryWithIndex],
    function_name: &str,
    owner: Option<OplogIndex>,
) -> Vec<OplogIndex> {
    entries
        .starts_of(function_name)
        .into_iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(params)
                if params.observational_owner == owner)
        })
        .map(|entry| entry.oplog_index)
        .collect()
}

/// The HTTP sends of `entries` outside every custom scope.
fn unowned_sends(entries: &[PublicOplogEntryWithIndex]) -> Vec<OplogIndex> {
    starts_owned_by(entries, HTTP_SEND, None)
}

/// The indices of the Ends of the Start at `start`.
fn ends_of(entries: &[PublicOplogEntryWithIndex], start: OplogIndex) -> Vec<OplogIndex> {
    entries
        .call(start)
        .ends
        .iter()
        .map(|end| end.oplog_index)
        .collect()
}

/// The indices of the Cancelled entries of the Start at `start`.
fn cancellations_of(entries: &[PublicOplogEntryWithIndex], start: OplogIndex) -> Vec<OplogIndex> {
    entries
        .call(start)
        .cancellations
        .iter()
        .map(|cancelled| cancelled.oplog_index)
        .collect()
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn ts_custom_durability_scopes_stay_apart_under_concurrency(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = CallbackServer::start().await?;
    let port = server.port;
    let fixture = Fixture::start(last_unique_id, deps, agent_sdk_ts, "scopes").await?;

    let nested = fixture
        .invoke("nested", data_value!(port as f64))
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(nested, vec!["0-nested", "1-root-sibling"]);

    let concurrent = fixture
        .invoke("concurrentSiblings", data_value!(port as f64))
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(
        concurrent,
        vec!["3-slow", "2-fast"],
        "the first sibling completes after the second"
    );

    let outside = fixture
        .invoke("outsideScopeWhileWaiting", data_value!(port as f64))
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(
        outside,
        vec!["5-scoped", "4-outside"],
        "the outside call completes while the custom body waits"
    );

    let oplog = fixture.oplog().await?;

    let (anchor, entries) = invocation_entries(&oplog, "nested");
    let starts = invocation_custom_starts(entries, anchor);
    let names: Vec<_> = starts.iter().map(|s| s.function_name.as_str()).collect();
    assert_eq!(names, vec![GENERATOR_PARENT, GENERATOR, GENERATOR]);
    assert_eq!(starts[0].parent, None, "the outer operation is at the root");
    assert_eq!(
        starts[1].parent,
        Some(starts[0].index),
        "the nested operation is a child of the outer one"
    );
    assert_eq!(
        starts[2].parent, None,
        "the later operation is a root sibling"
    );
    assert_eq!(entries.starts_of(HTTP_SEND).len(), 2);
    assert_eq!(sends_owned_by(entries, starts[1].index).len(), 1);
    assert_eq!(sends_owned_by(entries, starts[2].index).len(), 1);

    let (anchor, entries) = invocation_entries(&oplog, "concurrentSiblings");
    let mut starts = invocation_custom_starts(entries, anchor);
    starts.sort_by_key(|start| start.ordinal);
    assert_eq!(starts.len(), 2);
    assert_eq!(entries.starts_of(HTTP_SEND).len(), 2);
    for (ordinal, start) in starts.iter().enumerate() {
        assert_eq!(start.function_name, GENERATOR);
        assert_eq!(start.ordinal, ordinal as u64);
        assert_eq!(start.parent, None, "concurrent operations are siblings");
        assert_eq!(
            sends_owned_by(entries, start.index).len(),
            1,
            "each sibling owns exactly its own HTTP send"
        );
    }

    let (anchor, entries) = invocation_entries(&oplog, "outsideScopeWhileWaiting");
    let starts = invocation_custom_starts(entries, anchor);
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].parent, None);
    assert_eq!(entries.starts_of(HTTP_SEND).len(), 2);
    assert_eq!(
        sends_owned_by(entries, starts[0].index).len(),
        1,
        "the custom operation owns only its own HTTP send"
    );
    assert_eq!(
        unowned_sends(entries).len(),
        1,
        "the call outside the scope stays an ordinary host call"
    );

    let mut sorted = server.history();
    sorted.sort();
    assert_eq!(
        sorted,
        vec![
            "fast",
            "nested",
            "outside",
            "root-sibling",
            "scoped",
            "slow"
        ]
    );

    let after_recovery = assert_replay_repeats_nothing(
        &fixture.agent(),
        &server.history,
        data_value!(port as f64, "after"),
    )
    .await?
    .into_typed::<String>()?;
    assert_eq!(after_recovery, "6-after");

    Ok(())
}

/// The parent does not await its child, and still finishes only after it.
fn assert_unawaited_child_nests(oplog: &[PublicOplogEntryWithIndex]) {
    let (anchor, entries) = invocation_entries(oplog, "unawaitedChild");
    let starts = invocation_custom_starts(entries, anchor);
    let names: Vec<_> = starts.iter().map(|s| s.function_name.as_str()).collect();
    assert_eq!(names, vec![GENERATOR_PARENT, GENERATOR]);
    let (parent, child) = (&starts[0], &starts[1]);
    assert_eq!(parent.parent, None);
    assert_eq!(
        child.parent,
        Some(parent.index),
        "the unawaited child nests"
    );
    let parent_end = ends_of(entries, parent.index);
    let child_end = ends_of(entries, child.index);
    assert_eq!(parent_end.len(), 1);
    assert_eq!(child_end.len(), 1);
    assert!(
        child_end[0] < parent_end[0],
        "the parent finishes after its child"
    );
    assert_eq!(sends_owned_by(entries, child.index).len(), 1);
    assert_eq!(sends_owned_by(entries, parent.index).len(), 0);
}

/// A failing body leaves its operation unfinished; later work is back at the root.
fn assert_failing_body_leaves_its_operation_open(oplog: &[PublicOplogEntryWithIndex]) {
    let (anchor, entries) = invocation_entries(oplog, "failingBody");
    let starts = invocation_custom_starts(entries, anchor);
    assert_eq!(starts.len(), 1);
    assert_eq!(ends_of(entries, starts[0].index), Vec::<OplogIndex>::new());
    assert_eq!(entries.starts_of(HTTP_SEND).len(), 2);
    assert_eq!(sends_owned_by(entries, starts[0].index).len(), 1);
    assert_eq!(unowned_sends(entries).len(), 1);
}

/// A reaction that the body registered and that runs after the operation finished runs in the
/// nearest open scope, the root.
fn assert_escaped_work_runs_at_the_root(oplog: &[PublicOplogEntryWithIndex]) {
    let (anchor, entries) = invocation_entries(oplog, "escapedWork");
    let starts = invocation_custom_starts(entries, anchor);
    assert_eq!(starts.len(), 1);
    let end = ends_of(entries, starts[0].index);
    assert_eq!(end.len(), 1);
    assert_eq!(sends_owned_by(entries, starts[0].index).len(), 1);
    let root_sends = unowned_sends(entries);
    assert_eq!(
        root_sends.len(),
        1,
        "the escaped call is an ordinary host call"
    );
    assert!(
        root_sends[0] > end[0],
        "the escaped call runs after the End"
    );
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn ts_custom_durability_parents_wait_and_escaped_work_leaves_the_scope(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = CallbackServer::start().await?;
    let port = server.port;
    let fixture = Fixture::start(last_unique_id, deps, agent_sdk_ts, "lifecycle").await?;

    let parent = fixture
        .invoke("unawaitedChild", data_value!(port as f64))
        .await?
        .into_typed::<String>()?;
    assert_eq!(parent, "parent");
    let failure = fixture
        .invoke("failingBody", data_value!(port as f64))
        .await?
        .into_typed::<String>()?;
    assert_eq!(failure, "body failed");
    let escaped = fixture
        .invoke("escapedWork", data_value!(port as f64))
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(escaped.len(), 2);
    assert!(escaped[0].ends_with("-escape-scoped"), "{escaped:?}");
    assert!(escaped[1].ends_with("-escaped"), "{escaped:?}");

    let oplog = fixture.oplog().await?;
    assert_unawaited_child_nests(&oplog);
    assert_failing_body_leaves_its_operation_open(&oplog);
    assert_escaped_work_runs_at_the_root(&oplog);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn ts_custom_durability_recovers_one_completed_and_one_incomplete_sibling(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = PartialRecoveryServer::start(ReleaseRoute::Path { record: None }).await?;
    let fixture = Fixture::start(last_unique_id, deps, agent_sdk_ts, "partial-recovery").await?;

    let recovery = crash_with_one_sibling_incomplete(
        &fixture.agent(),
        &server,
        "concurrentFirstFinishes",
        data_value!(server.port as f64),
        PartialRecoveryTimeouts {
            gate: CALL_TIMEOUT,
            join: None,
        },
    )
    .await?;

    let anchor = recovery.anchor;
    let start = recovery
        .before
        .iter()
        .position(|entry| entry.oplog_index == anchor)
        .expect("the anchor is in the oplog");
    let entries = &recovery.before[start..];
    let mut siblings: Vec<_> = invocation_custom_starts(entries, anchor)
        .into_iter()
        .map(|start| {
            assert_eq!(start.function_name, GENERATOR);
            assert_eq!(start.parent, None);
            (start.index, start.ordinal)
        })
        .collect();
    // These siblings share an anchor; their ordinals identify guest initiation order even when
    // their Starts reach the oplog in the opposite order.
    siblings.sort_by_key(|(_, ordinal)| *ordinal);
    assert_eq!(siblings.len(), 2);
    assert_eq!((siblings[0].1, siblings[1].1), (0, 1));
    let (first, second) = (siblings[0].0, siblings[1].0);
    assert_siblings_before_crash(entries, first, second);
    // The timer of the completed body sleeps in its scope, so replay skips it with the body.
    let first_waits = starts_owned_by(entries, WAIT_FOR, Some(first));
    assert!(
        !first_waits.is_empty(),
        "the timer sleep belongs to its operation"
    );
    assert_eq!(
        starts_owned_by(entries, WAIT_FOR, None),
        Vec::<OplogIndex>::new(),
        "no timer sleep is a root call"
    );
    let release = unowned_sends(entries);
    assert_eq!(
        release.len(),
        1,
        "the release request is the only root send"
    );
    assert_eq!(ends_of(entries, release[0]).len(), 0);

    assert_eq!(
        recovery.result?.into_typed::<Vec<String>>()?,
        vec!["first", "second"]
    );
    assert_eq!(server.count("first"), 1);
    assert_eq!(server.count("second"), 2);

    let entries = &recovery.recovered[start..];
    let mut recovered_siblings: Vec<_> = invocation_custom_starts(entries, anchor)
        .into_iter()
        .map(|start| (start.index, start.ordinal))
        .collect();
    recovered_siblings.sort_by_key(|(_, ordinal)| *ordinal);
    assert_eq!(
        recovered_siblings, siblings,
        "recovery keeps both logical identities"
    );
    assert_siblings_recovered(entries, &[first, second], |sibling| {
        sends_owned_by(entries, sibling).len()
    });
    assert_eq!(
        starts_owned_by(entries, WAIT_FOR, Some(first)),
        first_waits,
        "completed replay records no new sleep"
    );
    assert_eq!(
        starts_owned_by(entries, WAIT_FOR, None),
        Vec::<OplogIndex>::new()
    );
    assert_release_recovered(entries, &release, &unowned_sends(entries), release[0]);
    assert_no_revert(entries, "recovery must not roll back sibling history");
    drop(server);
    Ok(())
}

/// The `End` and `Cancelled` entries of one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Terminals {
    ends: usize,
    cancellations: usize,
}

impl Terminals {
    fn of(entries: &[PublicOplogEntryWithIndex], start: OplogIndex) -> Self {
        let call = entries.call(start);
        Self {
            ends: call.ends.len(),
            cancellations: call.cancellations.len(),
        }
    }

    const ENDED: Self = Self {
        ends: 1,
        cancellations: 0,
    };
    const CANCELLED: Self = Self {
        ends: 0,
        cancellations: 1,
    };
    const NONE: Self = Self {
        ends: 0,
        cancellations: 0,
    };
}

/// Records each callback. `hang` is never answered; `hang-ready` is answered once `hang` has
/// arrived; `after-abort` notifies `checkpoint` and waits on `resume`.
struct CancelledCallServer {
    port: u16,
    history: History,
    checkpoint: Arc<Notify>,
    resume: Arc<Semaphore>,
    _server: LocalHttpServer,
}

impl CancelledCallServer {
    async fn start() -> anyhow::Result<Self> {
        let history = History::default();
        let hang_arrived = Arc::new(Notify::new());
        let checkpoint = Arc::new(Notify::new());
        let resume = Arc::new(Semaphore::new(0));

        let route_history = history.clone();
        let route_checkpoint = checkpoint.clone();
        let route_resume = resume.clone();
        let route = Router::new().route(
            "/callback",
            any(move |Query(params): Query<Params>| {
                let history = route_history.clone();
                let hang_arrived = hang_arrived.clone();
                let checkpoint = route_checkpoint.clone();
                let resume = route_resume.clone();
                async move {
                    history.lock().unwrap().push(params.payload.clone());
                    match params.payload.as_str() {
                        // Never answers; the guest aborts it.
                        "hang" => {
                            hang_arrived.notify_one();
                            std::future::pending::<()>().await;
                        }
                        "hang-ready" => hang_arrived.notified().await,
                        // The operation is still open, after its request was cancelled.
                        "after-abort" => {
                            checkpoint.notify_one();
                            let _ = resume.acquire().await;
                        }
                        _ => {}
                    }
                    params.payload
                }
            }),
        );
        let server = LocalHttpServer::serve(route).await?;
        Ok(Self {
            port: server.port(),
            history,
            checkpoint,
            resume,
            _server: server,
        })
    }

    fn count(&self, payload: &str) -> usize {
        self.history
            .lock()
            .unwrap()
            .iter()
            .filter(|p| *p == payload)
            .count()
    }
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn ts_custom_durability_recovers_a_request_cancelled_inside_an_open_operation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = CancelledCallServer::start().await?;
    let fixture = Fixture::start(last_unique_id, deps, agent_sdk_ts, "cancelled-call").await?;

    let invocation = fixture.spawn_invoke("cancelledCall", data_value!(server.port as f64));
    within(
        CALL_TIMEOUT,
        "the after-abort request",
        server.checkpoint.notified(),
    )
    .await?;
    fixture
        .executor
        .commit_oplog(&fixture.worker_id.agent_id)
        .await?;

    let before = fixture.oplog().await?;
    let start = invocation_start(&before, "cancelledCall");
    let anchor = before[start].oplog_index;
    let entries = &before[start..];
    let operations = invocation_custom_starts(entries, anchor);
    assert_eq!(operations.len(), 1);
    let operation = operations[0].index;
    assert_eq!(operations[0].parent, None);
    assert_eq!(
        ends_of(entries, operation).len(),
        0,
        "the operation is open"
    );
    let sends = sends_owned_by(entries, operation);
    assert_eq!(sends.len(), 3, "every request of the body belongs to it");
    let cancelled: Vec<_> = sends
        .iter()
        .copied()
        .filter(|send| !cancellations_of(entries, *send).is_empty())
        .collect();
    let ended: Vec<_> = sends
        .iter()
        .copied()
        .filter(|send| !ends_of(entries, *send).is_empty())
        .collect();
    assert_eq!(cancelled.len(), 1, "the aborted request is cancelled");
    assert_eq!(ended.len(), 1, "the ready request completed");
    assert!(
        cancellations_of(entries, cancelled[0])[0] > ends_of(entries, ended[0])[0],
        "the abort follows the ready answer"
    );
    assert_eq!(unowned_sends(entries), Vec::<OplogIndex>::new());

    fixture.executor.simulated_crash(&fixture.worker_id).await?;
    server.resume.close();
    assert_eq!(
        invocation.await??.into_typed::<Vec<String>>()?,
        vec!["aborted-AbortError", "after-cancel"]
    );
    // Recovery of an incomplete custom operation runs its whole body again.
    assert_eq!(
        server.count("hang"),
        2,
        "each attempt sends and aborts its own request"
    );
    assert_eq!(server.count("hang-ready"), 2);
    assert_eq!(server.count("after-abort"), 2);
    assert_eq!(server.count("after-cancel"), 1);

    let recovered = fixture.oplog().await?;
    let entries = &recovered[start..];
    let recovered_operations: Vec<_> = invocation_custom_starts(entries, anchor)
        .into_iter()
        .map(|start| start.index)
        .collect();
    assert_eq!(
        recovered_operations,
        vec![operation],
        "recovery keeps the identity of the operation"
    );
    assert_eq!(ends_of(entries, operation).len(), 1);
    // The first attempt keeps its terminals; its request open at the crash stays incomplete.
    assert_eq!(Terminals::of(entries, cancelled[0]), Terminals::CANCELLED);
    assert_eq!(Terminals::of(entries, ended[0]), Terminals::ENDED);
    let interrupted: Vec<_> = sends
        .iter()
        .copied()
        .filter(|send| *send != cancelled[0] && *send != ended[0])
        .collect();
    assert_eq!(interrupted.len(), 1);
    assert_eq!(Terminals::of(entries, interrupted[0]), Terminals::NONE);
    // The second attempt runs in the same scope, and its abort is again a cancellation there.
    let rerun: Vec<_> = sends_owned_by(entries, operation)
        .into_iter()
        .filter(|send| !sends.contains(send))
        .collect();
    assert_eq!(rerun.len(), 3);
    let mut rerun_terminals: Vec<_> = rerun
        .iter()
        .map(|send| Terminals::of(entries, *send))
        .collect();
    rerun_terminals.sort();
    assert_eq!(
        rerun_terminals,
        vec![Terminals::CANCELLED, Terminals::ENDED, Terminals::ENDED]
    );
    assert!(rerun.iter().all(|send| *send > interrupted[0]));
    let root_sends = unowned_sends(entries);
    assert_eq!(root_sends.len(), 1);
    assert!(root_sends[0] > ends_of(entries, operation)[0]);
    assert_no_revert(entries, "recovery must not roll back history");
    drop(server);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn ts_custom_durability_parent_admits_children_until_it_stops_waiting(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = CallbackServer::start().await?;
    let port = server.port;
    let fixture = Fixture::start(last_unique_id, deps, agent_sdk_ts, "late-children").await?;

    let result = fixture
        .invoke("lateChildren", data_value!(port as f64))
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(result.len(), 2);
    assert_eq!(result[0], "parent");
    assert!(result[1].ends_with("-late"), "{result:?}");

    let oplog = fixture.oplog().await?;
    let (anchor, entries) = invocation_entries(&oplog, "lateChildren");
    let starts = invocation_custom_starts(entries, anchor);
    let parent = starts
        .iter()
        .find(|start| start.function_name == GENERATOR_PARENT)
        .expect("parent Start");
    assert_eq!(parent.parent, None);
    let children: Vec<_> = starts
        .iter()
        .filter(|start| start.parent == Some(parent.index))
        .map(|start| start.index)
        .collect();
    assert_eq!(
        children.len(),
        2,
        "early and ready are children of the parent"
    );
    let roots: Vec<_> = starts
        .iter()
        .filter(|start| start.function_name == GENERATOR && start.parent.is_none())
        .collect();
    assert_eq!(roots.len(), 1, "late starts outside the parent");
    assert!(roots[0].index > children[1]);
    let parent_end = ends_of(entries, parent.index);
    assert_eq!(parent_end.len(), 1);
    for child in &children {
        let end = ends_of(entries, *child);
        assert_eq!(end.len(), 1);
        assert!(end[0] < parent_end[0], "the parent ends after its children");
    }
    assert_eq!(ends_of(entries, roots[0].index).len(), 1);
    for owner in children.iter().chain([&roots[0].index]) {
        assert_eq!(sends_owned_by(entries, *owner).len(), 1);
    }
    assert_eq!(sends_owned_by(entries, parent.index).len(), 0);

    let mut sorted = server.history();
    sorted.sort();
    assert_eq!(sorted, vec!["early", "late", "ready"]);

    let after_recovery = assert_replay_repeats_nothing(
        &fixture.agent(),
        &server.history,
        data_value!(port as f64, "after"),
    )
    .await?
    .into_typed::<String>()?;
    assert!(after_recovery.ends_with("-after"));
    Ok(())
}
