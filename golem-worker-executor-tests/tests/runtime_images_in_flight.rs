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

//! Runtime images that the periodic snapshots take while invocations of the agent run, and the
//! starts that continue those invocations from them.

use crate::Tracing;
use axum::Router;
use axum::extract::Path;
use axum::routing::get;
use golem_api_grpc::proto::golem::worker::LogEvent;
use golem_common::model::agent::{ParsedAgentKey, SnapshotKind};
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{
    OplogIndex, PublicOplogEntry, PublicOplogEntryWithIndex, PublicSnapshotState,
    RuntimeImageOpenEntries,
};
use golem_common::model::{AgentEvent, IdempotencyKey, OwnedAgentId};
use golem_common::schema::TypedSchemaValue;
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{AgentResult, TestDsl, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::OplogShape;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinHandle;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// How long a test waits for an image that is taken while invocations run.
const IMAGE_TIMEOUT: Duration = Duration::from_secs(30);
/// The period of the images, shorter than one timer of the guest.
const IMAGE_PERIOD: Duration = Duration::from_millis(200);
/// The words of the guest's heap, as in the fixture.
const HEAP_WORDS: usize = 1 << 17;

/// How often the peer got each request.
type Requests = Arc<Mutex<BTreeMap<String, u32>>>;

/// An agent of the fixture component whose requests go to a peer that counts them.
struct InFlightFixture {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    requests: Requests,
    _peer: LocalHttpServer,
}

async fn start_fixture(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    host_api_tests: &PrecompiledComponent,
    agent_type: &str,
) -> anyhow::Result<InFlightFixture> {
    let requests = Requests::default();
    let counted = requests.clone();
    let peer = LocalHttpServer::serve(Router::new().route(
        "/{tag}",
        get(move |Path(tag): Path<String>| async move {
            let mut counted = counted.lock().unwrap();
            let count = counted.entry(tag.clone()).or_default();
            *count += 1;
            format!("[{tag}#{count}]")
        }),
    ))
    .await?;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::configured(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::Periodic {
                period: IMAGE_PERIOD,
            };
            config.oplog.default_snapshot_kind = SnapshotKind::RuntimeImage;
            config.oplog.runtime_images_in_flight = true;
        }),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .with_env(
            agent_type,
            vec![("PORT".to_string(), peer.port().to_string())],
        )
        .store()
        .await?;
    let agent_id = agent_key!(agent_type, "in-flight");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    Ok(InFlightFixture {
        executor,
        component,
        agent_id,
        worker_id,
        requests,
        _peer: peer,
    })
}

impl InFlightFixture {
    fn spawn(
        &self,
        method: &str,
        params: TypedSchemaValue,
    ) -> JoinHandle<anyhow::Result<AgentResult>> {
        self.executor.spawn_invoke_and_await_with_key(
            &self.component,
            &self.agent_id,
            &IdempotencyKey::fresh(),
            method,
            params,
        )
    }

    /// Waits for an image with `invocations` invocations and at least one host call in flight, and
    /// gives its index.
    async fn image_in_flight(&self, invocations: usize) -> anyhow::Result<OplogIndex> {
        let oplog = self
            .executor
            .wait_for_oplog(
                &self.worker_id,
                IMAGE_TIMEOUT,
                format!("an image with {invocations} invocations in flight"),
                |oplog| first_image_in_flight(oplog, invocations).is_some(),
            )
            .await?;
        Ok(first_image_in_flight(&oplog, invocations).expect("the awaited image"))
    }

    async fn assert_settled(&self) -> anyhow::Result<()> {
        let oplog = self
            .executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?;
        OplogShape::of(&oplog).assert_settled();
        Ok(())
    }
}

fn open_entries(entry: &PublicOplogEntryWithIndex) -> Option<&RuntimeImageOpenEntries> {
    match &entry.entry {
        PublicOplogEntry::Snapshot(params) => match &params.state {
            PublicSnapshotState::RuntimeImage(image) => Some(&image.open_entries),
            PublicSnapshotState::Application(_) => None,
        },
        _ => None,
    }
}

fn first_image_in_flight(
    oplog: &[PublicOplogEntryWithIndex],
    invocations: usize,
) -> Option<OplogIndex> {
    oplog
        .iter()
        .find(|entry| {
            open_entries(entry)
                .is_some_and(|open| open.invocations.len() == invocations && !open.calls.is_empty())
        })
        .map(|entry| entry.oplog_index)
}

/// The record that the first start after the subscription to `events` restored. The events before
/// it are older ones that a new subscriber also gets.
async fn first_recovery(events: &mut UnboundedReceiver<LogEvent>) -> anyhow::Result<OplogIndex> {
    within(IMAGE_TIMEOUT, "the snapshot recovery event", async {
        while let Some(event) = events.recv().await {
            match AgentEvent::try_from(event) {
                Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                    return Ok(snapshot_index);
                }
                Ok(AgentEvent::SnapshotRecoveryFailed {
                    snapshot_index,
                    error,
                    ..
                }) => anyhow::bail!("the recovery from {snapshot_index} failed: {error}"),
                _ => {}
            }
        }
        anyhow::bail!("the events ended before the recovery")
    })
    .await?
}

/// The checksum of the heap that the guest fills in `rounds` rounds, in the format of its result.
fn heap_checksum(rounds: u64) -> String {
    let mut heap = vec![1u64; HEAP_WORDS];
    for round in 0..rounds {
        for (index, value) in heap.iter_mut().enumerate() {
            *value =
                value.wrapping_mul(6364136223846793005).rotate_left(17) ^ (index as u64 + round);
        }
    }
    let sum = heap
        .iter()
        .fold(0, |sum: u64, value| sum.rotate_left(1) ^ value);
    format!("{sum:x}")
}

/// Checks the result of a walk: the heap from before its first timer, and the answer to each
/// request, which the peer got once.
fn assert_walk(result: AgentResult, tag: &str, rounds: u64, steps: u32) -> anyhow::Result<()> {
    let result = result.into_typed::<String>()?;
    let (_random, rest) = result
        .split_once(' ')
        .expect("the random value of the walk");
    let answers = (0..steps)
        .map(|step| format!("[{tag}-{step}#1]"))
        .collect::<Vec<_>>()
        .join(";");
    assert_eq!(rest, format!("{} {answers}", heap_checksum(rounds)));
    Ok(())
}

/// Two walks with timers of different lengths, and an invocation that waits for them in the guest,
/// run when the image is taken. After the crash all three continue from it.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn overlapping_invocations_continue_from_an_image_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(deps, last_unique_id, host_api_tests, "OverlappingWalkers").await?;
    let slow = fixture.spawn("walk", data_value!("slow", 40u64, 1500u64, 3u32));
    let quick = fixture.spawn("walk", data_value!("quick", 20u64, 1100u64, 4u32));
    let both = fixture.spawn("walks_finished", data_value!(2u32));
    let image = fixture.image_in_flight(3).await?;

    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    assert_walk(slow.await??, "slow", 40, 3)?;
    assert_walk(quick.await??, "quick", 20, 4)?;
    let mut log = both.await??.into_typed::<Vec<String>>()?;
    log.sort();
    let sent = (0..4)
        .map(|step| format!("quick-{step}"))
        .chain((0..3).map(|step| format!("slow-{step}")))
        .collect::<Vec<_>>();
    assert_eq!(
        log,
        sent.iter()
            .map(|tag| format!("[{tag}#1]"))
            .collect::<Vec<_>>(),
        "the shared state of the agent has the steps of both walks"
    );
    assert_eq!(
        *fixture.requests.lock().unwrap(),
        sent.into_iter().map(|tag| (tag, 1)).collect(),
        "the peer got each request once"
    );
    assert!(
        first_recovery(&mut events).await? >= image,
        "the start after the crash used an image taken in flight"
    );
    fixture.assert_settled().await
}
