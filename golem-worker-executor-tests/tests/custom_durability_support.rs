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

//! Oplog queries and the partial-recovery scenario shared by the SDK custom-durability suites.

use anyhow::anyhow;
use axum::Router;
use axum::extract::Query;
use axum::routing::any;
use golem_common::model::OwnedAgentId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry, PublicOplogEntryWithIndex};
use golem_common::schema::TypedSchemaValue;
use golem_test_framework::dsl::{AgentResult, TestDsl, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::TestWorkerExecutor;
use pretty_assertions::assert_eq;
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore};
use tracing::Instrument;

pub(crate) const GENERATOR: &str = "golem-it::test-generator";
pub(crate) const HTTP_SEND: &str = "http::client::send";

pub(crate) type History = Arc<Mutex<Vec<String>>>;

/// A custom durable `Start` and its durable invocation identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CustomStart {
    pub index: OplogIndex,
    pub parent: Option<OplogIndex>,
    pub ordinal: u64,
    pub owner: Option<OplogIndex>,
}

/// The `Start`s of `function` whose durable invocation ID is anchored at `anchor`, in ordinal
/// order. A root operation is anchored at its agent invocation, a nested one at the `Start` of its
/// parent.
pub(crate) fn custom_starts(
    oplog: &[PublicOplogEntryWithIndex],
    function: &str,
    anchor: OplogIndex,
) -> Vec<CustomStart> {
    let mut starts: Vec<_> = oplog
        .starts_of(function)
        .into_iter()
        .filter_map(|entry| {
            let PublicOplogEntry::Start(params) = &entry.entry else {
                unreachable!("starts_of returns only Start entries")
            };
            let id = params.invocation_id.filter(|id| id.anchor == anchor)?;
            Some(CustomStart {
                index: entry.oplog_index,
                parent: params.parent_start_index,
                ordinal: id.ordinal,
                owner: params.observational_owner,
            })
        })
        .collect();
    starts.sort_by_key(|start| start.ordinal);
    starts
}

/// The HTTP sends that the custom operation starting at `owner` owns, in oplog order.
pub(crate) fn sends_owned_by(
    oplog: &[PublicOplogEntryWithIndex],
    owner: OplogIndex,
) -> Vec<OplogIndex> {
    oplog
        .owned_starts(owner)
        .into_iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == HTTP_SEND))
        .map(|entry| entry.oplog_index)
        .collect()
}

/// The HTTP sends at the root of the invocation at `anchor`, outside every custom operation.
pub(crate) fn root_sends(
    oplog: &[PublicOplogEntryWithIndex],
    anchor: OplogIndex,
) -> Vec<OplogIndex> {
    oplog
        .starts_of(HTTP_SEND)
        .into_iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.observational_owner.is_none()
                    && start.invocation_id.is_some_and(|id| id.anchor == anchor))
        })
        .map(|entry| entry.oplog_index)
        .collect()
}

/// The started agent that a custom-durability test invokes and crashes.
pub(crate) struct AgentUnderTest<'a> {
    pub executor: &'a TestWorkerExecutor,
    pub component: &'a ComponentDto,
    pub agent_id: &'a ParsedAgentKey,
    pub worker_id: &'a OwnedAgentId,
}

/// Crashes the agent and invokes `callback` with `input`, whose payload is `after`. Replay of the
/// earlier invocations must not repeat a recorded effect: afterwards `history` is the history
/// before the crash followed by `after`. Returns the result of `callback`.
pub(crate) async fn assert_replay_repeats_nothing(
    agent: &AgentUnderTest<'_>,
    history: &Mutex<Vec<String>>,
    input: TypedSchemaValue,
) -> anyhow::Result<AgentResult> {
    let before = history.lock().unwrap().clone();
    agent.executor.simulated_crash(agent.worker_id).await?;
    let result = agent
        .executor
        .invoke_and_await_agent(agent.component, agent.agent_id, "callback", input)
        .await?;
    let mut expected = before;
    expected.push("after".to_string());
    assert_eq!(
        *history.lock().unwrap(),
        expected,
        "replay must not repeat completed effects"
    );
    Ok(result)
}

/// How the guest of the partial-recovery scenario reports that its first sibling has finished.
pub(crate) enum ReleaseRoute {
    /// A request to `/release`, answered with `released`. `record` is the history entry it adds.
    Path { record: Option<&'static str> },
    /// A `/callback` request with the payload `release`, recorded and answered like every
    /// callback.
    CallbackPayload,
}

#[derive(Deserialize)]
struct CallbackParams {
    payload: String,
}

/// The server of "recovers one completed and one incomplete sibling". Every `/callback` request is
/// recorded on arrival. The request `first` is answered only after `second` has arrived; `second`
/// and the release request wait on `resume`, so the second sibling and the release stay in flight
/// until the test closes it. The release request notifies `checkpoint`.
pub(crate) struct PartialRecoveryServer {
    pub port: u16,
    pub history: History,
    pub checkpoint: Arc<Notify>,
    pub resume: Arc<Semaphore>,
    server: LocalHttpServer,
}

impl PartialRecoveryServer {
    pub(crate) async fn start(release: ReleaseRoute) -> anyhow::Result<Self> {
        Self::start_with(release, "", |_| Router::new()).await
    }

    /// As [`PartialRecoveryServer::start`]. The history entry of a callback is its payload after
    /// `callback_prefix`, and the server also serves the routes of `extra`, which may record to
    /// the history.
    pub(crate) async fn start_with(
        release: ReleaseRoute,
        callback_prefix: &'static str,
        extra: impl FnOnce(History) -> Router,
    ) -> anyhow::Result<Self> {
        let history = History::default();
        let second_arrived = Arc::new(Notify::new());
        let checkpoint = Arc::new(Notify::new());
        let resume = Arc::new(Semaphore::new(0));
        let release_on_callback = matches!(release, ReleaseRoute::CallbackPayload);

        let callback = {
            let history = history.clone();
            let checkpoint = checkpoint.clone();
            let resume = resume.clone();
            any(move |Query(params): Query<CallbackParams>| {
                let history = history.clone();
                let arrived = second_arrived.clone();
                let checkpoint = checkpoint.clone();
                let resume = resume.clone();
                async move {
                    history
                        .lock()
                        .unwrap()
                        .push(format!("{callback_prefix}{}", params.payload));
                    match params.payload.as_str() {
                        "first" => arrived.notified().await,
                        "second" => {
                            arrived.notify_one();
                            let _ = resume.acquire().await;
                        }
                        "release" if release_on_callback => {
                            checkpoint.notify_one();
                            let _ = resume.acquire().await;
                        }
                        _ => {}
                    }
                    params.payload
                }
            })
        };
        let mut router = Router::new().route("/callback", callback);
        if let ReleaseRoute::Path { record } = release {
            let history = history.clone();
            let checkpoint = checkpoint.clone();
            let resume = resume.clone();
            router = router.route(
                "/release",
                any(move || {
                    let history = history.clone();
                    let checkpoint = checkpoint.clone();
                    let resume = resume.clone();
                    async move {
                        if let Some(record) = record {
                            history.lock().unwrap().push(record.to_string());
                        }
                        // The guest sends this only after the first sibling has finished.
                        checkpoint.notify_one();
                        let _ = resume.acquire().await;
                        "released"
                    }
                }),
            );
        }
        let server = LocalHttpServer::serve(router.merge(extra(history.clone()))).await?;
        Ok(Self {
            port: server.port(),
            history,
            checkpoint,
            resume,
            server,
        })
    }

    pub(crate) fn env(&self) -> HashMap<String, String> {
        self.server.env()
    }

    pub(crate) fn history(&self) -> Vec<String> {
        self.history.lock().unwrap().clone()
    }

    /// How many times `entry` is in the history.
    pub(crate) fn count(&self, entry: &str) -> usize {
        self.history
            .lock()
            .unwrap()
            .iter()
            .filter(|recorded| *recorded == entry)
            .count()
    }
}

/// How long [`crash_with_one_sibling_incomplete`] waits.
pub(crate) struct PartialRecoveryTimeouts {
    /// For the release request.
    pub gate: Duration,
    /// For the invocation to return after the crash; `None` waits without a bound.
    pub join: Option<Duration>,
}

/// The oplogs and the result of the partial-recovery scenario.
pub(crate) struct PartialRecovery {
    pub result: anyhow::Result<AgentResult>,
    /// The committed oplog at the release, before the crash.
    pub before: Vec<PublicOplogEntryWithIndex>,
    /// The oplog after the recovered invocation returned.
    pub recovered: Vec<PublicOplogEntryWithIndex>,
    /// The index of the `AgentInvocationStarted` of `method`.
    pub anchor: OplogIndex,
}

/// Invokes `method`, which runs two sibling custom operations against a
/// [`PartialRecoveryServer`]. When the release request arrives, the first sibling has finished
/// and the second is in flight: commits and reads the oplog, crashes the agent, closes `resume`
/// (which also answers requests of the discarded store that are still connected), waits for the
/// recovered invocation and reads the oplog again.
pub(crate) async fn crash_with_one_sibling_incomplete(
    agent: &AgentUnderTest<'_>,
    server: &PartialRecoveryServer,
    method: &str,
    input: TypedSchemaValue,
    timeouts: PartialRecoveryTimeouts,
) -> anyhow::Result<PartialRecovery> {
    let invocation = tokio::spawn({
        let executor = agent.executor.clone();
        let component = agent.component.clone();
        let agent_id = agent.agent_id.clone();
        let method = method.to_string();
        async move {
            executor
                .invoke_and_await_agent(&component, &agent_id, &method, input)
                .await
        }
        .in_current_span()
    });
    within(
        timeouts.gate,
        "the release request",
        server.checkpoint.notified(),
    )
    .await?;
    agent
        .executor
        .commit_oplog(&agent.worker_id.agent_id)
        .await?;
    let before = agent
        .executor
        .get_oplog(agent.worker_id, OplogIndex::INITIAL)
        .await?;
    let anchor = before
        .method_starts(method)
        .first()
        .map(|entry| entry.oplog_index)
        .ok_or_else(|| anyhow!("no invocation of {method}"))?;

    agent.executor.simulated_crash(agent.worker_id).await?;
    server.resume.close();
    let result = match timeouts.join {
        Some(join) => within(join, format!("the recovered {method}"), invocation)
            .await
            .and_then(|joined| joined?),
        None => invocation
            .await
            .map_err(anyhow::Error::from)
            .and_then(|r| r),
    };
    let recovered = agent
        .executor
        .get_oplog(agent.worker_id, OplogIndex::INITIAL)
        .await?;
    Ok(PartialRecovery {
        result,
        before,
        recovered,
        anchor,
    })
}

/// Before the crash, the first sibling has its `End` and the second has none.
pub(crate) fn assert_siblings_before_crash(
    oplog: &[PublicOplogEntryWithIndex],
    completed: OplogIndex,
    incomplete: OplogIndex,
) {
    assert_eq!(
        oplog.call(completed).ends.len(),
        1,
        "the first sibling has finished"
    );
    assert_eq!(
        oplog.call(incomplete).ends.len(),
        0,
        "the second sibling is incomplete"
    );
}

/// After the recovery, each sibling has one `End` and owns at least one send, as `owned_sends`
/// counts them.
pub(crate) fn assert_siblings_recovered(
    oplog: &[PublicOplogEntryWithIndex],
    siblings: &[OplogIndex],
    owned_sends: impl Fn(OplogIndex) -> usize,
) {
    for sibling in siblings {
        assert_eq!(
            oplog.call(*sibling).ends.len(),
            1,
            "the sibling at {sibling} has finished"
        );
        assert!(
            owned_sends(*sibling) >= 1,
            "the sibling at {sibling} owns its send"
        );
    }
}

/// The release request is the same before and after the recovery, and its `Start` at `release`
/// completes.
pub(crate) fn assert_release_recovered<T: PartialEq + Debug>(
    oplog: &[PublicOplogEntryWithIndex],
    release_before: &[T],
    release_after: &[T],
    release: OplogIndex,
) {
    assert_eq!(
        release_after, release_before,
        "the release request completes under its original Start"
    );
    assert_eq!(oplog.call(release).ends.len(), 1);
}

/// No entry of `entries` is a `Revert`.
pub(crate) fn assert_no_revert(entries: &[PublicOplogEntryWithIndex], what: &str) {
    assert!(
        entries
            .iter()
            .all(|entry| !matches!(&entry.entry, PublicOplogEntry::Revert(_))),
        "{what}"
    );
}
