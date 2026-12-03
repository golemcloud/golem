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

//! Custom durable operations of the Scala SDK whose bodies run concurrently within one invocation.

use crate::Tracing;
use crate::custom_durability_support::{
    AgentUnderTest, CustomStart, GENERATOR, HTTP_SEND, PartialRecoveryServer,
    PartialRecoveryTimeouts, ReleaseRoute, assert_release_recovered, assert_replay_repeats_nothing,
    assert_siblings_before_crash, assert_siblings_recovered, crash_with_one_sibling_incomplete,
    custom_starts, root_sends, sends_owned_by,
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
use golem_test_framework::dsl::{AgentResult, TestDsl};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start,
};
use pretty_assertions::assert_eq;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::Notify;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("tool_streaming_scala")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// How long the partial-recovery test waits for the release request.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Deserialize)]
struct Params {
    payload: String,
}

/// A request that the callback server records on arrival but answers only after the event
/// `until`: `x` when the request `x` was answered, `arrived:x` when it arrived.
struct Hold {
    held: &'static str,
    until: &'static str,
}

/// A callback server that counts its effects and answers `<counter>-<payload>`, holding the
/// requests of `holds`.
struct CallbackServer {
    history: Arc<Mutex<Vec<String>>>,
    server: LocalHttpServer,
}

impl CallbackServer {
    async fn start(holds: &[Hold]) -> anyhow::Result<Self> {
        let history = Arc::new(Mutex::new(Vec::<String>::new()));
        let counter = Arc::new(AtomicU32::new(0));
        let holds: Arc<HashMap<String, String>> = Arc::new(
            holds
                .iter()
                .map(|hold| (hold.held.to_string(), hold.until.to_string()))
                .collect(),
        );
        let answered: Arc<Mutex<HashMap<String, Arc<Notify>>>> = Arc::default();
        let notify_for = move |answered: &Mutex<HashMap<String, Arc<Notify>>>, payload: &str| {
            answered
                .lock()
                .unwrap()
                .entry(payload.to_string())
                .or_insert_with(|| Arc::new(Notify::new()))
                .clone()
        };
        let server_history = history.clone();
        let route = Router::new().route(
            "/callback",
            any(move |Query(params): Query<Params>| {
                let history = server_history.clone();
                let counter = counter.clone();
                let holds = holds.clone();
                let answered = answered.clone();
                async move {
                    history.lock().unwrap().push(params.payload.clone());
                    notify_for(&answered, &format!("arrived:{}", params.payload)).notify_one();
                    if let Some(until) = holds.get(&params.payload) {
                        notify_for(&answered, until).notified().await;
                    }
                    let result = format!(
                        "{}-{}",
                        counter.fetch_add(1, Ordering::AcqRel),
                        params.payload
                    );
                    notify_for(&answered, &params.payload).notify_one();
                    result
                }
            }),
        );
        let server = LocalHttpServer::serve(route).await?;
        Ok(Self { history, server })
    }

    fn history(&self) -> Vec<String> {
        self.history.lock().unwrap().clone()
    }
}

/// A started `ScalaCustomDurability` agent that reaches its server through `PORT`.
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
        component: &PrecompiledComponent,
        name: &str,
        env: HashMap<String, String>,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, component)
            .store()
            .await?;
        let agent_id = agent_key!("ScalaCustomDurability", name);
        let worker_id = executor
            .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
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

    async fn crash(&self) -> anyhow::Result<()> {
        self.executor.simulated_crash(&self.worker_id).await
    }
}

/// A [`CallbackServer`] and an agent that calls it.
struct CallbackScenario {
    server: CallbackServer,
    agent: Fixture,
}

impl CallbackScenario {
    /// Starts a [`CallbackServer`] with `holds` and an agent named `name` that calls it.
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        component: &PrecompiledComponent,
        name: &str,
        holds: &[Hold],
    ) -> anyhow::Result<Self> {
        let server = CallbackServer::start(holds).await?;
        let agent =
            Fixture::start(last_unique_id, deps, component, name, server.server.env()).await?;
        Ok(Self { server, agent })
    }
}

/// The HTTP sends of the invocation at `anchor` that carry a durable invocation ID, owned or not.
fn anchored_sends(oplog: &[PublicOplogEntryWithIndex], anchor: OplogIndex) -> Vec<CustomStart> {
    custom_starts(oplog, HTTP_SEND, anchor)
}

fn method_anchor(oplog: &[PublicOplogEntryWithIndex], method: &str) -> OplogIndex {
    oplog
        .method_starts(method)
        .first()
        .unwrap_or_else(|| panic!("no agent invocation of {method}"))
        .oplog_index
}

/// The number of HTTP sends that the custom operation at `owner` owns.
fn http_sends_owned_by(oplog: &[PublicOplogEntryWithIndex], owner: OplogIndex) -> usize {
    sends_owned_by(oplog, owner).len()
}

/// The number of HTTP sends outside every custom operation, of any invocation.
fn unowned_http_sends(oplog: &[PublicOplogEntryWithIndex]) -> usize {
    oplog
        .starts_of(HTTP_SEND)
        .into_iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.observational_owner.is_none())
        })
        .count()
}

/// The index of the `End` that completes the call started at `start`, if any.
fn end_of(oplog: &[PublicOplogEntryWithIndex], start: OplogIndex) -> Option<OplogIndex> {
    oplog.call(start).ends.first().map(|end| end.oplog_index)
}

fn describe_sends(oplog: &[PublicOplogEntryWithIndex]) -> Vec<&PublicOplogEntryWithIndex> {
    oplog.starts_of(HTTP_SEND)
}

fn assert_siblings_with_own_effects(oplog: &[PublicOplogEntryWithIndex], siblings: &[CustomStart]) {
    for (ordinal, sibling) in siblings.iter().enumerate() {
        assert_eq!(sibling.parent, None, "concurrent operations are siblings");
        assert_eq!(sibling.ordinal, ordinal as u64);
        assert_eq!(
            http_sends_owned_by(oplog, sibling.index),
            1,
            "each sibling owns exactly its own HTTP call; sends: {:#?}",
            describe_sends(oplog)
        );
    }
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn scala_custom_durability_siblings_complete_in_adverse_order(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The first sibling's request is answered only after the second one.
    let CallbackScenario { server, agent } = CallbackScenario::start(
        last_unique_id,
        deps,
        component,
        "adverse-order",
        &[Hold {
            held: "slow",
            until: "fast",
        }],
    )
    .await?;

    let concurrent = agent
        .invoke("concurrentNoInput", data_value!())
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(concurrent, vec!["1-slow", "0-fast"]);

    let oplog = agent.oplog().await?;
    let anchor = method_anchor(&oplog, "concurrentNoInput");
    let siblings = custom_starts(&oplog, GENERATOR, anchor);
    assert_eq!(siblings.len(), 2, "starts: {siblings:#?}");
    assert_siblings_with_own_effects(&oplog, &siblings);

    agent.crash().await?;
    let after = agent
        .invoke("callback", data_value!("after"))
        .await?
        .into_typed::<String>()?;
    assert_eq!(after, "2-after");
    // The siblings send concurrently, so their requests may arrive in either order; the server
    // fixes only the order of the answers.
    let mut history = server.history();
    history.sort();
    assert_eq!(
        history,
        vec!["after", "fast", "slow"],
        "replay must not repeat completed custom operations"
    );
    let oplog = agent.oplog().await?;
    assert_eq!(
        custom_starts(&oplog, GENERATOR, anchor),
        siblings,
        "replay must not open new custom operations"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn scala_custom_durability_root_call_while_scope_waits(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // Each request waits for the other one to arrive, so both are in flight at the same time.
    let CallbackScenario { server, agent } = CallbackScenario::start(
        last_unique_id,
        deps,
        component,
        "root-call",
        &[
            Hold {
                held: "held",
                until: "arrived:root",
            },
            Hold {
                held: "root",
                until: "arrived:held",
            },
        ],
    )
    .await?;

    let result = agent
        .invoke("rootCallWhileScopeWaits", data_value!())
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(result.len(), 2);
    assert!(
        result[0].ends_with("-held") && result[1].ends_with("-root"),
        "{result:?}"
    );

    let oplog = agent.oplog().await?;
    let anchor = method_anchor(&oplog, "rootCallWhileScopeWaits");
    let held = custom_starts(&oplog, GENERATOR, anchor);
    assert_eq!(held.len(), 1, "starts: {held:#?}");
    assert_eq!(held[0].parent, None);
    assert_eq!(http_sends_owned_by(&oplog, held[0].index), 1);
    assert_eq!(
        unowned_http_sends(&oplog),
        1,
        "the root-level call is an ordinary replayable call; sends: {:#?}",
        describe_sends(&oplog)
    );

    agent.crash().await?;
    let after = agent
        .invoke("callback", data_value!("after"))
        .await?
        .into_typed::<String>()?;
    assert_eq!(after, "2-after");
    let mut history = server.history();
    history[..2].sort();
    assert_eq!(history, vec!["held", "root", "after"]);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn scala_custom_durability_nested_operation_has_outer_parent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let CallbackScenario { server, agent } =
        CallbackScenario::start(last_unique_id, deps, component, "nested", &[]).await?;

    let result = agent
        .invoke("nestedNoInput", data_value!())
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(result, vec!["0-nested", "1-root-sibling"]);

    let oplog = agent.oplog().await?;
    let anchor = method_anchor(&oplog, "nestedNoInput");
    let outer = custom_starts(&oplog, "golem-it::test-generator-parent", anchor);
    assert_eq!(outer.len(), 1);
    assert_eq!(outer[0].parent, None);
    assert_eq!(outer[0].ordinal, 0);
    // A nested operation's identity is numbered under its enclosing operation's Start.
    let nested = custom_starts(&oplog, GENERATOR, outer[0].index);
    assert_eq!(nested.len(), 1, "starts: {:#?}", oplog.starts_of(GENERATOR));
    assert_eq!(
        nested[0].parent,
        Some(outer[0].index),
        "the nested operation has the outer operation as its parent"
    );
    assert_eq!(nested[0].ordinal, 0);
    let root_sibling = custom_starts(&oplog, GENERATOR, anchor);
    assert_eq!(root_sibling.len(), 1);
    assert_eq!(
        root_sibling[0].parent, None,
        "the root sibling has no parent"
    );
    assert_eq!(root_sibling[0].ordinal, 1);
    assert_eq!(http_sends_owned_by(&oplog, nested[0].index), 1);
    assert_eq!(http_sends_owned_by(&oplog, root_sibling[0].index), 1);
    assert_eq!(http_sends_owned_by(&oplog, outer[0].index), 0);

    agent.crash().await?;
    let after = agent
        .invoke("callback", data_value!("after"))
        .await?
        .into_typed::<String>()?;
    assert_eq!(after, "2-after");
    assert_eq!(server.history(), vec!["nested", "root-sibling", "after"]);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn scala_custom_durability_continuation_runs_in_registering_scope(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let CallbackScenario { server, agent } =
        CallbackScenario::start(last_unique_id, deps, component, "cross-scope", &[]).await?;

    let result = agent
        .invoke("crossScopeCompletion", data_value!())
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(result, vec!["1-receiver", "0-completer"]);

    let oplog = agent.oplog().await?;
    let anchor = method_anchor(&oplog, "crossScopeCompletion");
    let receiver = custom_starts(&oplog, "golem-it::test-receiver", anchor);
    let completer = custom_starts(&oplog, "golem-it::test-completer", anchor);
    assert_eq!(receiver.len(), 1);
    assert_eq!(completer.len(), 1);
    assert_eq!(receiver[0].parent, None);
    assert_eq!(completer[0].parent, None, "operations are siblings");
    assert_eq!(
        http_sends_owned_by(&oplog, receiver[0].index),
        1,
        "the continuation that the completer resumes runs in the receiver's scope; sends: {:#?}",
        describe_sends(&oplog)
    );
    assert_eq!(http_sends_owned_by(&oplog, completer[0].index), 1);

    agent.crash().await?;
    let after = agent
        .invoke("callback", data_value!("after"))
        .await?
        .into_typed::<String>()?;
    assert_eq!(after, "2-after");
    assert_eq!(server.history(), vec!["completer", "receiver", "after"]);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn scala_custom_durability_recovers_one_completed_and_one_incomplete_sibling(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let server = PartialRecoveryServer::start(ReleaseRoute::CallbackPayload).await?;
    let agent = Fixture::start(
        last_unique_id,
        deps,
        component,
        "partial-recovery",
        server.env(),
    )
    .await?;

    let recovery = crash_with_one_sibling_incomplete(
        &agent.agent(),
        &server,
        "concurrentFirstFinishes",
        data_value!(),
        PartialRecoveryTimeouts {
            gate: RELEASE_TIMEOUT,
            join: None,
        },
    )
    .await?;

    let before = &recovery.before;
    let anchor = recovery.anchor;
    let siblings = custom_starts(before, GENERATOR, anchor);
    assert_eq!(siblings.len(), 2, "starts: {siblings:#?}");
    assert!(siblings.iter().all(|sibling| sibling.parent.is_none()));
    assert_siblings_before_crash(before, siblings[0].index, siblings[1].index);
    let release_sends = anchored_sends(before, anchor);
    assert_eq!(
        release_sends.len(),
        1,
        "the release request is a root-level call"
    );
    let release = release_sends[0];
    assert_eq!(release.owner, None);
    assert_eq!(release.parent, None);
    assert_eq!(release.ordinal, 2);

    assert_eq!(
        recovery.result?.into_typed::<Vec<String>>()?,
        vec!["first", "second"]
    );
    assert_eq!(server.count("first"), 1);
    assert_eq!(server.count("second"), 2);

    let recovered = &recovery.recovered;
    assert_eq!(
        custom_starts(recovered, GENERATOR, anchor),
        siblings,
        "recovery keeps both identities"
    );
    let sibling_starts: Vec<_> = siblings.iter().map(|sibling| sibling.index).collect();
    assert_siblings_recovered(recovered, &sibling_starts, |sibling| {
        http_sends_owned_by(recovered, sibling)
    });
    assert_release_recovered(
        recovered,
        &[release],
        &anchored_sends(recovered, anchor),
        release.index,
    );
    drop(server);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn scala_custom_durability_failed_body_leaves_no_scope_behind(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let CallbackScenario { server, agent } =
        CallbackScenario::start(last_unique_id, deps, component, "failed-body", &[]).await?;
    let result = agent.invoke("failedBody", data_value!()).await?;
    let oplog = agent.oplog().await?;
    let anchor = method_anchor(&oplog, "failedBody");
    let result = result.into_typed::<Vec<String>>()?;
    assert_eq!(
        result,
        vec!["body failed", "1-after-failure", "2-root-after"]
    );

    let failing = custom_starts(&oplog, "golem-it::test-failing", anchor);
    assert_eq!(failing.len(), 1);
    assert_eq!(failing[0].parent, None);
    assert_eq!(failing[0].ordinal, 0);
    assert_eq!(http_sends_owned_by(&oplog, failing[0].index), 1);
    assert_eq!(
        end_of(&oplog, failing[0].index),
        None,
        "a failed body records no result"
    );
    let after = custom_starts(&oplog, GENERATOR, anchor);
    assert_eq!(after.len(), 1, "starts: {after:#?}");
    assert_eq!(
        after[0].parent, None,
        "the dropped operation is not a parent of later work"
    );
    assert_eq!(after[0].ordinal, 1);
    assert_eq!(http_sends_owned_by(&oplog, after[0].index), 1);
    assert!(end_of(&oplog, after[0].index).is_some());
    assert_eq!(
        root_sends(&oplog, anchor).len(),
        1,
        "the root call after the failure is not owned by it"
    );

    agent.crash().await?;
    agent.invoke("callback", data_value!("after")).await?;
    let history = server.history();
    let count = |payload: &str| history.iter().filter(|p| *p == payload).count();
    assert_eq!(
        count("fail"),
        1,
        "replay of a completed invocation repeats no effect of the failed body: {history:?}"
    );
    assert_eq!(count("after-failure"), 1, "history: {history:?}");
    assert_eq!(count("root-after"), 1, "history: {history:?}");
    assert_eq!(count("after"), 1, "history: {history:?}");
    let recovered = agent.oplog().await?;
    assert_eq!(
        custom_starts(&recovered, "golem-it::test-failing", anchor),
        failing
    );
    assert_eq!(custom_starts(&recovered, GENERATOR, anchor), after);
    assert_eq!(
        end_of(&recovered, failing[0].index),
        None,
        "replay does not repair the dropped operation"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn scala_custom_durability_parasitic_continuations_follow_the_completer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let CallbackScenario { server, agent } = CallbackScenario::start(
        last_unique_id,
        deps,
        component,
        "parasitic",
        &[Hold {
            held: "completer-after",
            until: "arrived:crossed",
        }],
    )
    .await?;
    let result = agent
        .invoke("parasiticContinuations", data_value!())
        .await?;
    let oplog = agent.oplog().await?;
    let anchor = method_anchor(&oplog, "parasiticContinuations");
    let result = result.into_typed::<Vec<String>>()?;
    assert_eq!(result.len(), 3);
    for (answer, payload) in
        result
            .iter()
            .zip(["inside-parasitic", "receiver-after", "completer-after"])
    {
        assert!(answer.ends_with(&format!("-{payload}")), "{result:?}");
    }

    let owned = |function: &str| {
        let starts = custom_starts(&oplog, function, anchor);
        assert_eq!(starts.len(), 1, "{function}");
        assert_eq!(starts[0].parent, None, "{function}");
        http_sends_owned_by(&oplog, starts[0].index)
    };
    assert_eq!(
        owned("golem-it::test-parasitic-inside"),
        2,
        "a parasitic continuation completed in its own scope stays in it"
    );
    assert_eq!(
        owned("golem-it::test-parasitic-completer"),
        3,
        "a parasitic continuation runs in the scope of the code that completes its source"
    );
    assert_eq!(
        owned("golem-it::test-parasitic-receiver"),
        1,
        "a continuation registered through the Golem execution context returns to its scope"
    );
    assert_eq!(root_sends(&oplog, anchor).len(), 0);

    assert_replay_repeats_nothing(&agent.agent(), &server.history, data_value!("after")).await?;

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn scala_custom_durability_promise_conversions_stay_in_scope(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let CallbackScenario { server, agent } = CallbackScenario::start(
        last_unique_id,
        deps,
        component,
        "promise",
        &[Hold {
            held: "root-promise",
            until: "arrived:promise-sibling",
        }],
    )
    .await?;
    let result = agent.invoke("promiseConversion", data_value!()).await?;
    let oplog = agent.oplog().await?;
    let anchor = method_anchor(&oplog, "promiseConversion");
    let result = result.into_typed::<Vec<String>>()?;
    assert!(
        result[0].ends_with("-js-then") && result[1].ends_with("-promise-sibling"),
        "{result:?}"
    );

    let converted = custom_starts(&oplog, "golem-it::test-promise", anchor);
    let sibling = custom_starts(&oplog, GENERATOR, anchor);
    assert_eq!(converted.len(), 1);
    assert_eq!(sibling.len(), 1);
    assert_eq!(converted[0].parent, None);
    assert_eq!(sibling[0].parent, None);
    assert_eq!(
        http_sends_owned_by(&oplog, converted[0].index),
        3,
        "a root promise awaited in the body, a future converted to a promise and its JavaScript \
         `then` all continue in the operation; sends: {:#?}",
        describe_sends(&oplog)
    );
    assert_eq!(http_sends_owned_by(&oplog, sibling[0].index), 1);
    assert_eq!(
        root_sends(&oplog, anchor).len(),
        1,
        "the promise started at the root stays at the root"
    );

    assert_replay_repeats_nothing(&agent.agent(), &server.history, data_value!("after")).await?;

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn scala_custom_durability_escaped_work_runs_in_nearest_open_scope(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let CallbackScenario { server, agent } =
        CallbackScenario::start(last_unique_id, deps, component, "escaped", &[]).await?;
    let result = agent.invoke("escapedWork", data_value!()).await?;
    let oplog = agent.oplog().await?;
    let anchor = method_anchor(&oplog, "escapedWork");
    let result = result.into_typed::<String>()?;
    assert_eq!(result, "inner,1-escaped,0-child");

    let outer = custom_starts(&oplog, "golem-it::test-escape-outer", anchor);
    assert_eq!(outer.len(), 1);
    assert_eq!(outer[0].parent, None);
    let inner = custom_starts(&oplog, "golem-it::test-escape-inner", outer[0].index);
    assert_eq!(inner.len(), 1);
    assert_eq!(inner[0].parent, Some(outer[0].index));
    let child = custom_starts(&oplog, "golem-it::test-escape-child", inner[0].index);
    assert_eq!(child.len(), 1);
    assert_eq!(child[0].parent, Some(inner[0].index));

    let inner_end = end_of(&oplog, inner[0].index).expect("inner operation finished");
    let child_end = end_of(&oplog, child[0].index).expect("child operation finished");
    assert!(
        child_end < inner_end,
        "the inner operation finishes only after the child it did not await"
    );
    assert_eq!(http_sends_owned_by(&oplog, child[0].index), 1);
    assert_eq!(http_sends_owned_by(&oplog, inner[0].index), 0);
    let escaped_send = *sends_owned_by(&oplog, outer[0].index)
        .first()
        .expect("the escaped request is owned by the nearest open operation");
    assert!(
        escaped_send > inner_end,
        "the escaped request starts after its scope closed"
    );
    assert_eq!(http_sends_owned_by(&oplog, outer[0].index), 1);
    assert_eq!(root_sends(&oplog, anchor).len(), 0);

    assert_replay_repeats_nothing(&agent.agent(), &server.history, data_value!("after")).await?;

    Ok(())
}
