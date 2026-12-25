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
use golem_common::model::agent::{
    ParsedAgentKey, RevertToOplogIndex, RevertWorkerTarget, SnapshotKind,
};
use golem_common::model::card::parse_polymorphic_permission;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{
    AgentError, OplogEntry, OplogIndex, OplogPayload, PayloadId, PublicAgentInvocation,
    PublicOplogEntry, PublicOplogEntryWithIndex, PublicSnapshotState, RuntimeImageOpenEntries,
    SnapshotState,
};
use golem_common::model::{
    AgentEvent, AgentStatus, IdempotencyKey, InvocationId, OwnedAgentId, PromiseId,
};
use golem_common::schema::TypedSchemaValue;
use golem_common::{agent_key, data_value};
use golem_schema::model::CardId;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::storage::blob::{BlobStorageNamespace, NormalizedBlobPath};
use golem_test_framework::dsl::{AgentResult, TestDsl, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{OplogShape, OplogView};
use golem_worker_executor::services::golem_config::{GolemConfig, SnapshotPolicy};
use golem_worker_executor::services::resource_limits::ResourceLimits;
use golem_worker_executor_test_utils::blob_storage_decorator::{
    BlobStorageDecorator, BlobStorageInner, WrappedBlobStorage,
};
use golem_worker_executor_test_utils::{
    EmulatedWorkerService, LastUniqueId, PrecompiledComponent, Teardown, TestContext,
    TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies,
    WorkerServiceOptions, assert_worker_error, fixed_invocation_limits, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;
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

/// The blob storage of the images, in which a test can hold an upload and make reads fail. The
/// agents of these tests have no other payloads there.
#[derive(Debug, Default)]
struct ImageStorage {
    /// Every image reads back with a changed byte.
    damaged: AtomicBool,
    /// Reads of these images fail.
    unavailable: Mutex<Vec<PayloadId>>,
    /// The next upload of an image waits here.
    held_upload: Mutex<Option<UploadGate>>,
}

#[derive(Debug)]
struct UploadGate {
    entered: oneshot::Sender<()>,
    released: oneshot::Receiver<()>,
}

impl ImageStorage {
    /// Holds the next upload of an image. The receiver completes when the upload waits, and the
    /// sender lets it go on.
    fn hold_next_upload(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, upload_entered) = oneshot::channel();
        let (release, released) = oneshot::channel();
        *self.held_upload.lock().unwrap() = Some(UploadGate { entered, released });
        (upload_entered, release)
    }

    fn is_unavailable(&self, path: &NormalizedBlobPath<'_>) -> bool {
        let name = path.to_path_buf().to_string_lossy().into_owned();
        self.unavailable
            .lock()
            .unwrap()
            .iter()
            .any(|payload| name.contains(&payload.to_string()))
    }
}

#[async_trait::async_trait]
impl BlobStorageDecorator for ImageStorage {
    async fn get_raw_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        let is_image = matches!(namespace, BlobStorageNamespace::OplogPayload { .. });
        if is_image && self.is_unavailable(path) {
            anyhow::bail!("the image is unavailable");
        }
        let damaged = is_image && self.damaged.load(Ordering::SeqCst);
        let mut data = inner
            .get_raw_at(target_label, op_label, namespace, path)
            .await?;
        if damaged && let Some(last) = data.as_mut().and_then(|data| data.last_mut()) {
            *last ^= 1;
        }
        Ok(data)
    }

    async fn put_raw_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> anyhow::Result<()> {
        if matches!(namespace, BlobStorageNamespace::OplogPayload { .. }) {
            let gate = self.held_upload.lock().unwrap().take();
            if let Some(gate) = gate {
                let _ = gate.entered.send(());
                let _ = gate.released.await;
            }
        }
        inner
            .put_raw_at(target_label, op_label, namespace, path, data)
            .await
    }
}

/// How often the peer got each request.
type Requests = Arc<Mutex<BTreeMap<String, u32>>>;

/// What an executor of the fixture starts with.
#[derive(Clone)]
struct ExecutorSettings {
    /// Changes the configuration, in which the executor takes images in flight.
    configure: fn(&mut GolemConfig),
    resource_limits: Option<Arc<dyn ResourceLimits>>,
    image_storage: Arc<ImageStorage>,
    worker_service: EmulatedWorkerService,
}

impl ExecutorSettings {
    fn overrides(&self) -> TestExecutorOverrides {
        let configure = self.configure;
        TestExecutorOverrides {
            wrap_blob_storage: Some(self.image_storage.clone().wrap_blob_storage()),
            resource_limits: self.resource_limits.clone(),
            ..TestExecutorOverrides::configured(move |config| {
                config.oplog.default_snapshot_kind = SnapshotKind::RuntimeImage;
                config.oplog.runtime_images_in_flight = true;
                configure(config);
            })
        }
        .with_worker_service(&self.worker_service)
    }
}

/// An agent of the fixture component whose requests go to a peer that counts them.
struct InFlightFixture {
    executor: TestWorkerExecutor,
    settings: ExecutorSettings,
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    requests: Requests,
    image_storage: Arc<ImageStorage>,
    _peer: LocalHttpServer,
}

/// The images are due every [`IMAGE_PERIOD`].
fn frequent_images(config: &mut GolemConfig) {
    config.oplog.default_snapshotting = SnapshotPolicy::Periodic {
        period: IMAGE_PERIOD,
    };
}

/// As [`frequent_images`], but only between the invocations.
fn frequent_images_at_idle(config: &mut GolemConfig) {
    frequent_images(config);
    config.oplog.runtime_images_in_flight = false;
}

/// The agent suspends soon in a wait, and takes images only then.
fn images_at_suspension(config: &mut GolemConfig) {
    config.oplog.default_snapshotting = SnapshotPolicy::Periodic {
        period: Duration::from_secs(3600),
    };
    config.suspend.suspend_after = Duration::from_secs(1);
    config.suspend.wait_suspend_grace = Duration::from_millis(100);
    config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
}

/// The first image is due while the agent waits for the timers, and the second one long after the
/// first of them.
fn one_image_before_the_timers(config: &mut GolemConfig) {
    config.oplog.default_snapshotting = SnapshotPolicy::Periodic {
        period: Duration::from_secs(4),
    };
}

fn images_after_three_invocations(config: &mut GolemConfig) {
    config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 3 };
}

async fn start_fixture(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    host_api_tests: &PrecompiledComponent,
    agent_type: &str,
    configure: fn(&mut GolemConfig),
) -> anyhow::Result<InFlightFixture> {
    start_limited_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        agent_type,
        configure,
        None,
    )
    .await
}

/// [`start_fixture`] on an executor with these account limits.
async fn start_limited_fixture(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    host_api_tests: &PrecompiledComponent,
    agent_type: &str,
    configure: fn(&mut GolemConfig),
    resource_limits: Option<Arc<dyn ResourceLimits>>,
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
    let image_storage = Arc::new(ImageStorage::default());
    // It resumes the forks of the agent.
    let worker_service = EmulatedWorkerService::start(WorkerServiceOptions::default()).await?;
    let settings = ExecutorSettings {
        configure,
        resource_limits,
        image_storage: image_storage.clone(),
        worker_service,
    };
    let executor = start_with_overrides(deps, &context, settings.overrides()).await?;
    let port = vec![("PORT".to_string(), peer.port().to_string())];
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .with_env("SerialSleeper", port.clone())
        .with_env("SerialWaiter", port.clone())
        .with_env("OverlappingWalkers", port)
        .grant(
            "SerialWaiter",
            [
                parse_polymorphic_permission("card(*) @ * : inspect : *")?,
                parse_polymorphic_permission("card(*) @ * : derive : *")?,
            ],
        )
        .store()
        .await?;
    let agent_id = agent_key!(agent_type, "in-flight");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    Ok(InFlightFixture {
        executor,
        settings,
        component,
        agent_id,
        worker_id,
        requests,
        image_storage,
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

    /// Waits for an image with one invocation that waits for a timer, and gives its index.
    async fn image_in_timer(&self) -> anyhow::Result<OplogIndex> {
        let holds_timer = |oplog: &[PublicOplogEntryWithIndex]| {
            oplog.iter().find_map(|image| {
                let calls = &open_entries(image)?.calls;
                oplog
                    .iter()
                    .any(|entry| {
                        calls.contains(&entry.oplog_index)
                            && matches!(&entry.entry, PublicOplogEntry::Start(start)
                                if start.function_name.contains("monotonic-clock"))
                    })
                    .then_some(image.oplog_index)
            })
        };
        let oplog = self
            .executor
            .wait_for_oplog(
                &self.worker_id,
                IMAGE_TIMEOUT,
                "an image that holds a timer",
                |oplog| holds_timer(oplog).is_some(),
            )
            .await?;
        Ok(holds_timer(&oplog).expect("the awaited image"))
    }

    async fn oplog(&self) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        self.executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await
    }

    /// The payloads of the images that the agent has so far.
    async fn image_payloads(&self) -> Vec<PayloadId> {
        let images = self
            .executor
            .stored_oplog(&self.worker_id.agent_id)
            .await
            .into_iter()
            .filter_map(|entry| match entry {
                OplogEntry::Snapshot {
                    state:
                        SnapshotState::RuntimeImage {
                            payload: OplogPayload::External { payload_id, .. },
                            ..
                        },
                    ..
                } => Some(payload_id),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(!images.is_empty(), "the agent has images in blob storage");
        images
    }

    async fn revert_to(&self, last_oplog_index: OplogIndex) -> anyhow::Result<()> {
        self.executor
            .revert(
                &self.worker_id,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex { last_oplog_index }),
            )
            .await
    }

    async fn assert_settled(&self) -> anyhow::Result<()> {
        OplogShape::of(&self.oplog().await?).assert_settled();
        Ok(())
    }

    /// Checks that the peer got each of `tags` once and no other request.
    fn assert_requested_once(&self, tags: &[&str]) {
        assert_eq!(
            *self.requests.lock().unwrap(),
            tags.iter().map(|tag| (tag.to_string(), 1)).collect(),
            "the peer got each request once"
        );
    }

    async fn finished(&self) -> anyhow::Result<Vec<String>> {
        self.executor
            .invoke_and_await_typed::<Vec<String>>(
                &self.component,
                &self.agent_id,
                "finished",
                data_value!(),
            )
            .await
    }

    /// The scope cards that `derive_around_timer` derived.
    async fn derived_cards(&self) -> anyhow::Result<Vec<CardId>> {
        self.executor
            .invoke_and_await_typed::<Vec<CardId>>(
                &self.component,
                &self.agent_id,
                "derived_cards",
                data_value!(),
            )
            .await
    }

    /// Damages every image of the settled agent and restarts the executor, so that the agent
    /// replays its whole history. Checks that this replay accepts the entries that the starts from
    /// images wrote, and gives the results `finished`. Returns the fixture with the replayed agent.
    async fn assert_full_replay_gives(self, finished: &[String]) -> anyhow::Result<Self> {
        let configure = self.settings.configure;
        self.assert_full_replay_with(configure, finished).await
    }

    /// [`Self::assert_full_replay_gives`] on an executor with another configuration.
    async fn assert_full_replay_with(
        mut self,
        configure: fn(&mut GolemConfig),
        finished: &[String],
    ) -> anyhow::Result<Self> {
        self.assert_settled().await?;
        self.image_storage.damaged.store(true, Ordering::SeqCst);
        self.settings.configure = configure;
        self.executor = self
            .executor
            .restart_with(Teardown::Release, self.settings.overrides())
            .await?;
        let mut events = self.executor.capture_output(&self.worker_id).await?;
        assert_eq!(self.finished().await?, finished);
        let recoveries = recoveries(&mut events);
        assert!(
            !recoveries.is_empty() && recoveries.iter().all(|(_, error)| error.is_some()),
            "the start tried an image, and restored none of the damaged ones: {recoveries:?}"
        );
        Ok(self)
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

/// The images that hold a waiting host call.
fn images_in_flight(oplog: &[PublicOplogEntryWithIndex]) -> Vec<OplogIndex> {
    oplog
        .iter()
        .filter(|entry| open_entries(entry).is_some_and(|open| !open.calls.is_empty()))
        .map(|entry| entry.oplog_index)
        .collect()
}

pub(crate) fn first_image_in_flight(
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
pub(crate) async fn first_recovery(
    events: &mut UnboundedReceiver<LogEvent>,
) -> anyhow::Result<OplogIndex> {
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

/// The recoveries of the agent since the subscription to `events`: the record of each, and the
/// error of one that failed.
fn recoveries(events: &mut UnboundedReceiver<LogEvent>) -> Vec<(OplogIndex, Option<String>)> {
    let mut recoveries = Vec::new();
    while let Ok(event) = events.try_recv() {
        match AgentEvent::try_from(event) {
            Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                recoveries.push((snapshot_index, None));
            }
            Ok(AgentEvent::SnapshotRecoveryFailed {
                snapshot_index,
                error,
                ..
            }) => recoveries.push((snapshot_index, Some(error))),
            _ => {}
        }
    }
    recoveries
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
    let mut fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "OverlappingWalkers",
        frequent_images,
    )
    .await?;
    let slow = fixture.spawn("walk", data_value!("slow", 40u64, 1500u64, 3u32));
    let quick = fixture.spawn("walk", data_value!("quick", 20u64, 1100u64, 4u32));
    let both = fixture.spawn("walks_finished", data_value!(2u32));
    let image = fixture.image_in_flight(3).await?;

    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    assert_walk(slow.await??, "slow", 40, 3)?;
    assert_walk(quick.await??, "quick", 20, 4)?;
    let log = both.await??.into_typed::<Vec<String>>()?;
    let (quick_steps, slow_steps): (Vec<_>, Vec<_>) = log
        .iter()
        .map(String::as_str)
        .partition(|answer| answer.starts_with("[quick"));
    assert_eq!(
        (&quick_steps[..], &slow_steps[..]),
        (
            &["[quick-0#1]", "[quick-1#1]", "[quick-2#1]", "[quick-3#1]"][..],
            &["[slow-0#1]", "[slow-1#1]", "[slow-2#1]"][..]
        ),
        "the shared state of the agent has the steps of both walks in their order"
    );
    fixture.assert_requested_once(&[
        "quick-0", "quick-1", "quick-2", "quick-3", "slow-0", "slow-1", "slow-2",
    ]);
    assert!(
        first_recovery(&mut events).await? >= image,
        "the start after the crash used an image taken in flight"
    );
    fixture.assert_settled().await?;

    fixture.image_storage.damaged.store(true, Ordering::SeqCst);
    fixture.executor = fixture.executor.restart(Teardown::Release).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    let replayed = fixture
        .executor
        .invoke_and_await_typed::<Vec<String>>(
            &fixture.component,
            &fixture.agent_id,
            "log",
            data_value!(),
        )
        .await?;
    assert_eq!(
        replayed, log,
        "a full replay interleaves the walks as the restored agent did"
    );
    let recoveries = recoveries(&mut events);
    assert!(
        !recoveries.is_empty() && recoveries.iter().all(|(_, error)| error.is_some()),
        "the start restored none of the damaged images: {recoveries:?}"
    );
    Ok(())
}

/// Checks the result of `SerialSleeper.run`: the heap from before its first timer, and the
/// answer to each request, which the peer got once.
fn assert_run(result: &str, rounds: u64, millis: u64, naps: u32) {
    let parts = result.split(' ').collect::<Vec<_>>();
    let steps = std::iter::once("[before#1]".to_string())
        .chain((0..naps).map(|nap| format!("({millis}, {})[after-{nap}#1]", 2 * millis)))
        .collect::<Vec<_>>()
        .join(";");
    let result = parts[1..parts.len() - 1].join(" ");
    assert_eq!(result, format!("{} {steps}", heap_checksum(rounds)));
}

/// The only invocation of a serial agent waits for two timers when the image is taken. After the
/// crash it continues from the image, and the agent takes images of it again.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_serial_invocation_continues_from_an_image_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialSleeper",
        frequent_images,
    )
    .await?;
    let run = fixture.spawn("run", data_value!(40u64, 800u64, 3u32));
    let image = fixture.image_in_flight(1).await?;

    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;
    let before_restart = fixture
        .executor
        .get_oplog(&fixture.worker_id, OplogIndex::INITIAL)
        .await?;
    let crashed_at = before_restart.last().expect("an entry").oplog_index;

    let result = run.await??.into_typed::<String>()?;
    assert_run(&result, 40, 800, 3);
    fixture.assert_requested_once(&["before", "after-0", "after-1", "after-2"]);
    assert!(
        first_recovery(&mut events).await? >= image,
        "the start after the crash used an image taken in flight"
    );
    assert!(
        images_in_flight(&fixture.oplog().await?).last() > Some(&crashed_at),
        "the recovered invocation is in an image again"
    );
    assert_eq!(fixture.finished().await?, std::slice::from_ref(&result));
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// The agent suspends in each pair of timers, after it wrote an image, and each start continues
/// from that image. A start that suspends again does the same.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_suspended_invocation_continues_from_the_image_of_its_suspension(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialSleeper",
        images_at_suspension,
    )
    .await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    let result = fixture
        .spawn("run", data_value!(40u64, 4000u64, 2u32))
        .await??
        .into_typed::<String>()?;
    assert_run(&result, 40, 4000, 2);
    fixture.assert_requested_once(&["before", "after-0", "after-1"]);

    let images = images_in_flight(&fixture.oplog().await?);
    assert!(
        images.len() >= 2,
        "an image in each pair of timers: {images:?}"
    );
    assert_eq!(
        recoveries(&mut events),
        images
            .into_iter()
            .map(|image| (image, None))
            .collect::<Vec<_>>(),
        "each start restores the image of the suspension before it"
    );
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// An invocation waits for a promise. Suspensions without any work between them write one image.
/// The promise completes while the agent is not loaded, and the invocation continues from the
/// image.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_wait_for_a_promise_continues_from_one_image_over_several_suspensions(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        images_at_suspension,
    )
    .await?;
    let gate = fixture
        .executor
        .invoke_and_await_typed::<PromiseId>(
            &fixture.component,
            &fixture.agent_id,
            "create_gate",
            data_value!(),
        )
        .await?;
    let waiting = fixture.spawn("wait_for_gate", data_value!(gate.clone(), 40u64));
    let suspended = async |suspensions: usize| {
        fixture
            .executor
            .wait_for_oplog(
                &fixture.worker_id,
                IMAGE_TIMEOUT,
                format!("suspension {suspensions}"),
                |oplog| {
                    oplog
                        .iter()
                        .filter(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_)))
                        .count()
                        >= suspensions
                },
            )
            .await?;
        fixture
            .executor
            .wait_for_status(&fixture.worker_id, AgentStatus::Suspended, IMAGE_TIMEOUT)
            .await
    };
    suspended(1).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.resume(&fixture.worker_id, false).await?;
    suspended(2).await?;
    let images = images_in_flight(&fixture.oplog().await?);
    assert_eq!(
        images.len(),
        1,
        "the second suspension did no work before it"
    );
    assert_eq!(first_recovery(&mut events).await?, images[0]);

    fixture
        .executor
        .complete_promise(&fixture.worker_id.environment_id, &gate, b"open".to_vec())
        .await?;
    let result = waiting.await??.into_typed::<String>()?;
    assert_eq!(
        result,
        format!("{} open [opened#1]", heap_checksum(40)),
        "the wait gave the data of the promise to the restored invocation"
    );
    fixture.assert_requested_once(&["opened"]);
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// Crashes the caller while `method` waits for the result of an invocation of another agent, and
/// checks that the wait goes on from the image and the target ran once.
async fn assert_waits_for_the_other_agent(
    fixture: InFlightFixture,
    method: &str,
) -> anyhow::Result<()> {
    let waiting = fixture.spawn(method, data_value!("target", 40u64, 1000u64, 4u32));
    let image = fixture.image_in_flight(1).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let result = waiting.await??.into_typed::<String>()?;
    let parts = result.split(' ').collect::<Vec<_>>();
    assert_eq!(
        (parts[0], &parts[2..]),
        (
            heap_checksum(40).as_str(),
            &[
                heap_checksum(1).as_str(),
                "[called-0#1];[called-1#1];[called-2#1];[called-3#1]",
                "[returned#1]"
            ][..]
        )
    );
    fixture.assert_requested_once(&["called-0", "called-1", "called-2", "called-3", "returned"]);
    let target = fixture.executor.keyed_agent_id(
        fixture.component.environment_id,
        &agent_key!("OverlappingWalkers", "target"),
    )?;
    let walks = fixture
        .executor
        .get_oplog(&target, OplogIndex::INITIAL)
        .await?
        .count_of(|entry| {
            matches!(entry, PublicOplogEntry::AgentInvocationStarted(started)
                if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(walk)
                    if walk.method_name == "walk"))
        });
    assert_eq!(walks, 1, "the target accepted the call once");
    assert!(
        first_recovery(&mut events).await? >= image,
        "the start after the crash used an image taken in flight"
    );
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// The caller waits in `invoke-and-await` at the image.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_call_of_another_agent_continues_from_an_image_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    assert_waits_for_the_other_agent(fixture, "call_walk").await
}

/// The caller waits in the `await` of an invocation handle at the image.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_awaited_invocation_continues_from_an_image_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    assert_waits_for_the_other_agent(fixture, "await_walk").await
}

/// A scope card that the invocation derives after the restored timer gets the identity that a
/// full replay gives it.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_scope_card_derived_after_an_image_keeps_its_identity_in_a_full_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    let deriving = fixture.spawn("derive_around_timer", data_value!(3000u64));
    let image = fixture.image_in_flight(1).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let result = deriving.await??.into_typed::<String>()?;
    assert_eq!(result, format!("{} derived", heap_checksum(1)));
    let cards = fixture.derived_cards().await?;
    assert!(
        matches!(&cards[..], [before, after] if before != after),
        "the restored invocation mints a new identity: {cards:?}"
    );
    assert!(
        first_recovery(&mut events).await? >= image,
        "the start after the crash used an image taken in flight"
    );
    let replayed = fixture.assert_full_replay_gives(&[result]).await?;
    assert_eq!(replayed.derived_cards().await?, cards);
    Ok(())
}

/// The crash comes after the `End` of the first timer is recorded and before the guest gets it, so
/// it follows the image that holds the timer as a wait. The start delivers that completion and
/// waits for the second timer.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_timer_that_completed_after_the_image_is_delivered_from_the_oplog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialSleeper",
        one_image_before_the_timers,
    )
    .await?;
    let run = fixture.spawn("run", data_value!(40u64, 5000u64, 1u32));
    let image = fixture.image_in_flight(1).await?;
    let mut recorded = fixture
        .executor
        .gate_next_call_end(&fixture.worker_id.agent_id, true)
        .await;
    within(
        IMAGE_TIMEOUT,
        "the recorded end of the first timer",
        recorded.entered(),
    )
    .await?;
    let timer = recorded.start_index();
    let crashed = fixture.oplog().await?;
    let call = crashed.call(timer);
    assert!(
        matches!(&call.start.expect("the Start").entry, PublicOplogEntry::Start(start)
            if start.function_name.ends_with("monotonic-clock::wait-for")
                && start.parent_start_index.is_none()),
        "the timer itself ended, not a call that it made: {}",
        crashed.describe()
    );
    assert_eq!(images_in_flight(&crashed), [image]);
    assert!(
        crashed
            .iter()
            .filter(|entry| entry.oplog_index == image)
            .find_map(open_entries)
            .expect("the image")
            .calls
            .contains(&timer),
        "the image holds the timer as a wait"
    );
    assert_eq!(
        (&call.ends[..], &call.deliveries[..]),
        (&[crashed.last().expect("an entry")][..], &[][..]),
        "the history ends with the undelivered end of the timer"
    );
    run.abort();
    fixture.executor = fixture.executor.crash_at_gate(recorded).await?;

    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    let finished = fixture.finished().await?;
    let [result] = &finished[..] else {
        panic!("one finished run: {finished:?}")
    };
    assert_run(result, 40, 5000, 1);
    fixture.assert_requested_once(&["before", "after-0"]);
    assert_eq!(first_recovery(&mut events).await?, image);
    let oplog = fixture.oplog().await?;
    let call = oplog.call(timer);
    assert_eq!((call.ends.len(), call.deliveries.len()), (1, 1));
    fixture.assert_full_replay_gives(&finished).await?;
    Ok(())
}

/// The timers of the first wait end while its image is uploaded, so the invocation goes on to the
/// second wait in the same run of the Store. The suspension of that wait takes an image first too.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_wait_after_a_slow_upload_is_in_an_image_before_it_suspends(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialSleeper",
        images_at_suspension,
    )
    .await?;
    let (uploading, release) = fixture.image_storage.hold_next_upload();
    let run = fixture.spawn("run", data_value!(40u64, 3000u64, 2u32));
    within(IMAGE_TIMEOUT, "the upload of the first image", uploading).await??;
    // Both timers started before the capture, and the longer one takes this time.
    tokio::time::sleep(Duration::from_millis(6000)).await;
    release.send(()).expect("the upload waits");

    let result = run.await??.into_typed::<String>()?;
    assert_run(&result, 40, 3000, 2);
    fixture.assert_requested_once(&["before", "after-0", "after-1"]);
    let oplog = fixture.oplog().await?;
    let suspended = oplog
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::Suspend(_)))
        .expect("the invocation suspends in the second wait");
    let covering = images_in_flight(&oplog)
        .into_iter()
        .rfind(|image| *image < suspended)
        .expect("an image before the suspension");
    let timers = oplog
        .starts_of("clocks::monotonic-clock::wait-for")
        .iter()
        .map(|start| start.oplog_index)
        .collect::<Vec<_>>();
    let [_, _, second_wait @ ..] = &timers[..] else {
        panic!("two timers in each of two waits: {timers:?}")
    };
    assert_eq!(second_wait.len(), 2);
    let open = oplog
        .iter()
        .filter(|entry| entry.oplog_index == covering)
        .find_map(open_entries)
        .expect("the image");
    assert!(
        second_wait.iter().all(|timer| open.calls.contains(timer)),
        "the image before the first suspension holds the second wait: {}",
        oplog.describe()
    );
    let calls_until_suspension = oplog
        .iter()
        .filter(|entry| entry.oplog_index > covering && entry.oplog_index < suspended)
        .filter(|entry| {
            matches!(
                entry.entry,
                PublicOplogEntry::Start(_) | PublicOplogEntry::End(_)
            )
        })
        .count();
    assert_eq!(
        calls_until_suspension,
        0,
        "the image at {covering} holds the wait that suspends at {suspended}: {}",
        oplog.describe()
    );
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// The number of finished invocations makes an image due while another invocation runs.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn finished_invocations_make_an_image_of_a_running_one_due(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "OverlappingWalkers",
        images_after_three_invocations,
    )
    .await?;
    let walk = fixture.spawn("walk", data_value!("slow", 40u64, 6000u64, 1u32));
    for _ in 0..3 {
        fixture
            .executor
            .invoke_and_await_agent(&fixture.component, &fixture.agent_id, "log", data_value!())
            .await?;
    }
    let image = fixture.image_in_flight(1).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    assert_walk(walk.await??, "slow", 40, 1)?;
    fixture.assert_requested_once(&["slow-0"]);
    assert_eq!(first_recovery(&mut events).await?, image);
    fixture.assert_settled().await
}

/// An image taken in flight covers the invocations that made it due: no other snapshot follows when
/// the running invocation ends, and the next one comes after as many invocations again.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_image_in_flight_starts_the_next_count_of_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "OverlappingWalkers",
        images_after_three_invocations,
    )
    .await?;
    let finish_two = async || {
        for _ in 0..2 {
            fixture
                .executor
                .invoke_and_await_agent(&fixture.component, &fixture.agent_id, "log", data_value!())
                .await?;
        }
        anyhow::Ok(())
    };
    let walk = fixture.spawn("walk", data_value!("slow", 40u64, 4000u64, 1u32));
    // The initialization of the agent is the first of the three.
    finish_two().await?;
    let image = fixture.image_in_flight(1).await?;
    assert_walk(walk.await??, "slow", 40, 1)?;
    // The walk is the first of the next three.
    finish_two().await?;
    let oplog = fixture
        .executor
        .wait_for_oplog(
            &fixture.worker_id,
            IMAGE_TIMEOUT,
            "the snapshot after three more invocations",
            |oplog| oplog.snapshot_indexes().len() >= 2,
        )
        .await?;

    let snapshots = oplog.snapshot_indexes();
    let finished_before = |index: OplogIndex| {
        oplog
            .iter()
            .filter(|entry| entry.oplog_index < index)
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
            .count()
    };
    assert_eq!(snapshots[0], image);
    assert_eq!(
        snapshots
            .iter()
            .map(|index| finished_before(*index))
            .collect::<Vec<_>>(),
        [3, 6],
        "one snapshot after each three invocations: {}",
        oplog.describe()
    );
    fixture.assert_settled().await
}

/// How many calls of each limited kind one invocation may make.
const CALL_LIMIT: u32 = 2;
/// A limit that no invocation of these tests reaches.
const UNREACHED_LIMIT: u32 = 1000;

/// An agent whose invocations make at most `http_calls` requests and `rpc_calls` calls of other
/// agents.
async fn start_call_limited_fixture(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    host_api_tests: &PrecompiledComponent,
    http_calls: u32,
    rpc_calls: u32,
) -> anyhow::Result<InFlightFixture> {
    start_limited_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
        Some(fixed_invocation_limits(
            u64::from(http_calls),
            u64::from(rpc_calls),
        )),
    )
    .await
}

/// Makes [`CALL_LIMIT`] calls of each kind before the image and `after` calls after a crash that
/// follows the image.
async fn spend_the_limit_and_crash(
    fixture: &InFlightFixture,
    after: u32,
) -> anyhow::Result<JoinHandle<anyhow::Result<AgentResult>>> {
    let calls = fixture.spawn(
        "calls_around_timer",
        data_value!("target", CALL_LIMIT, 4000u64, after),
    );
    fixture.image_in_timer().await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;
    Ok(calls)
}

/// Neither a start from an image nor a full replay counts the calls before the crash against the
/// limits of the invocation.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn calls_before_an_image_do_not_count_after_the_start_as_in_a_full_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let limited = async || {
        start_call_limited_fixture(deps, last_unique_id, host_api_tests, CALL_LIMIT, CALL_LIMIT)
            .await
    };
    let expected = format!(
        "{} [call-0#1];[call-1#1];[call-2#1];[call-3#1]",
        heap_checksum(1)
    );

    let from_image = limited().await?;
    let mut events = from_image
        .executor
        .capture_output(&from_image.worker_id)
        .await?;
    let calls = spend_the_limit_and_crash(&from_image, CALL_LIMIT).await?;
    assert_eq!(calls.await??.into_typed::<String>()?, expected);
    first_recovery(&mut events).await?;
    from_image
        .assert_full_replay_gives(std::slice::from_ref(&expected))
        .await?;

    let from_start = limited().await?;
    let calls = from_start.spawn(
        "calls_around_timer",
        data_value!("target", CALL_LIMIT, 4000u64, CALL_LIMIT),
    );
    from_start.image_in_timer().await?;
    from_start
        .image_storage
        .damaged
        .store(true, Ordering::SeqCst);
    let mut events = from_start
        .executor
        .capture_output(&from_start.worker_id)
        .await?;
    from_start
        .executor
        .simulated_crash(&from_start.worker_id)
        .await?;
    assert_eq!(calls.await??.into_typed::<String>()?, expected);
    assert!(
        matches!(&recoveries(&mut events)[..], [(_, Some(_)), ..]),
        "the start rejected the damaged image"
    );
    Ok(())
}

/// The limit of the calls of other agents holds for those that an invocation makes after its start
/// from an image.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn the_rpc_call_limit_holds_after_a_start_from_an_image(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_call_limited_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        UNREACHED_LIMIT,
        CALL_LIMIT,
    )
    .await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    let calls = spend_the_limit_and_crash(&fixture, CALL_LIMIT + 1).await?;
    let error = calls
        .await?
        .expect_err("the invocation makes more calls than the limit after the start");
    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::ExceededRpcCallLimit,
            ..
        }
    );
    first_recovery(&mut events).await?;
    fixture.assert_requested_once(&["call-0", "call-1", "call-2", "call-3"]);
    Ok(())
}

/// The limit of the requests holds for those that an invocation makes after its start from an
/// image.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn the_http_call_limit_holds_after_a_start_from_an_image(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_call_limited_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        CALL_LIMIT,
        UNREACHED_LIMIT,
    )
    .await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    let calls = spend_the_limit_and_crash(&fixture, CALL_LIMIT + 1).await?;
    let error = calls
        .await?
        .expect_err("the invocation makes more requests than the limit after the start");
    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::ExceededHttpCallLimit,
            ..
        }
    );
    first_recovery(&mut events).await?;
    fixture.assert_requested_once(&["call-0", "call-1", "call-2", "call-3"]);
    Ok(())
}

/// Spawns `method` and gives the ID of its invocation too.
async fn spawn_cancellable(
    fixture: &InFlightFixture,
    method: &str,
    millis: u64,
) -> anyhow::Result<(JoinHandle<anyhow::Result<AgentResult>>, InvocationId)> {
    let key = IdempotencyKey::fresh();
    let waiting = fixture.executor.spawn_invoke_and_await_with_key(
        &fixture.component,
        &fixture.agent_id,
        &key,
        method,
        data_value!(millis),
    );
    let started = |oplog: &[PublicOplogEntryWithIndex]| {
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
            .count()
            == 2
    };
    fixture
        .executor
        .wait_for_oplog(
            &fixture.worker_id,
            IMAGE_TIMEOUT,
            "the start of the method after the constructor",
            |oplog| started(oplog),
        )
        .await?;
    let invocation = fixture
        .executor
        .external_invocation_key(&fixture.worker_id.agent_id, &key, method)
        .await?;
    Ok((waiting, invocation))
}

async fn cancel_deliveries(fixture: &InFlightFixture) -> Vec<OplogIndex> {
    fixture
        .executor
        .stored_oplog(&fixture.worker_id.agent_id)
        .await
        .iter()
        .zip(1u64..)
        .filter(|(entry, _)| matches!(entry, OplogEntry::InvocationCancelDelivered { .. }))
        .map(|(_, index)| OplogIndex::from_u64(index))
        .collect()
}

/// The guest got the cancel request before the image. The restored invocation still has it, and
/// gets no second one.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_cancel_request_from_before_the_image_stays_delivered(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    let (waiting, invocation) =
        spawn_cancellable(&fixture, "wait_for_cancel_around_timer", 4000).await?;
    assert!(
        fixture
            .executor
            .cancel_invocation(&fixture.worker_id, &invocation)
            .await?
    );
    let image = fixture.image_in_flight(1).await?;
    let delivered = cancel_deliveries(&fixture).await;
    assert!(
        matches!(&delivered[..], [marker] if *marker < image),
        "the request reached the guest before the image: {delivered:?}"
    );
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let result = waiting.await??.into_typed::<String>()?;
    assert_eq!(
        result,
        format!("{} cancelled around the timer", heap_checksum(1))
    );
    assert!(first_recovery(&mut events).await? >= image);
    assert_eq!(cancel_deliveries(&fixture).await, delivered);
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// The cancel request comes after the image and before the crash. The restored invocation gets it
/// once.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_cancel_request_from_after_the_image_reaches_the_restored_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    let (waiting, invocation) =
        spawn_cancellable(&fixture, "wait_for_cancel_after_timer", 4000).await?;
    let image = fixture.image_in_flight(1).await?;
    assert!(
        fixture
            .executor
            .cancel_invocation(&fixture.worker_id, &invocation)
            .await?
    );
    assert_eq!(cancel_deliveries(&fixture).await, []);
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let result = waiting.await??.into_typed::<String>()?;
    assert_eq!(
        result,
        format!("{} cancelled after the timer", heap_checksum(1))
    );
    assert!(first_recovery(&mut events).await? >= image);
    assert_eq!(cancel_deliveries(&fixture).await.len(), 1);
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// Writes a copy of the image in flight whose record names other open entries, and crashes the
/// agent. The start rejects the copy and continues from the image.
async fn assert_rejects_other_open_entries(
    fixture: InFlightFixture,
    change: fn(&mut RuntimeImageOpenEntries),
) -> anyhow::Result<()> {
    let run = fixture.spawn("run", data_value!(40u64, 4000u64, 1u32));
    let image = fixture.image_in_flight(1).await?;
    let agent = &fixture.worker_id.agent_id;
    let mut copy = fixture.executor.stored_oplog(agent).await[image.as_u64() as usize - 1].clone();
    let OplogEntry::Snapshot {
        state: SnapshotState::RuntimeImage { open_entries, .. },
        ..
    } = &mut copy
    else {
        panic!("the entry at {image} is the runtime image");
    };
    change(open_entries);
    let copy = fixture
        .executor
        .add_and_commit_oplog_entry(agent, copy)
        .await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let result = run.await??.into_typed::<String>()?;
    assert_run(&result, 40, 4000, 1);
    fixture.assert_requested_once(&["before", "after-0"]);
    let recoveries = recoveries(&mut events);
    assert!(
        matches!(
            &recoveries[..],
            [(rejected, Some(_)), (restored, None)] if *rejected == copy && *restored == image
        ),
        "the start rejects the copy at {copy} and restores the image at {image}: {recoveries:?}"
    );
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// The record leaves out the calls that the image holds.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_record_without_the_open_calls_of_its_image_falls_back_to_the_image_before_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialSleeper",
        frequent_images,
    )
    .await?;
    assert_rejects_other_open_entries(fixture, |open| open.calls.clear()).await
}

/// The record names an entry that starts no invocation.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_record_with_an_open_entry_that_starts_nothing_falls_back_to_the_image_before_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialSleeper",
        frequent_images,
    )
    .await?;
    assert_rejects_other_open_entries(fixture, |open| {
        open.invocations.insert(0, OplogIndex::INITIAL);
    })
    .await
}

/// The record names an entry that did not exist at the image.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_record_with_an_open_entry_after_it_falls_back_to_the_image_before_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialSleeper",
        frequent_images,
    )
    .await?;
    assert_rejects_other_open_entries(fixture, |open| {
        open.calls.push(OplogIndex::from_u64(1_000_000));
    })
    .await
}

/// The storage does not answer the first read of an open entry, so that start replays without the
/// open entries and cannot use the image. The record stays valid for later starts.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_open_entry_that_does_not_read_once_skips_the_image_and_does_not_reject_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialSleeper",
        images_at_suspension,
    )
    .await?;
    let agent = &fixture.worker_id.agent_id;
    let run = fixture.spawn("run", data_value!(40u64, 10_000u64, 1u32));
    let image = fixture.image_in_flight(1).await?;
    fixture
        .executor
        .wait_for_status(&fixture.worker_id, AgentStatus::Suspended, IMAGE_TIMEOUT)
        .await?;
    let oplog = fixture.oplog().await?;
    let open = oplog
        .iter()
        .filter(|entry| entry.oplog_index == image)
        .find_map(open_entries)
        .expect("the image");
    fixture.executor.fail_next_oplog_read(agent, open.calls[0]);
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    recoveries(&mut events);
    fixture.executor.resume(&fixture.worker_id, false).await?;

    let result = run.await??.into_typed::<String>()?;
    assert_run(&result, 40, 10_000, 1);
    fixture.assert_requested_once(&["before", "after-0"]);
    let recoveries = recoveries(&mut events);
    let skipped = format!("skips the open entry {}", open.invocations[0]);
    assert!(
        matches!(&recoveries[..], [(record, Some(error)), ..]
            if *record == image && error.contains(&skipped)),
        "the start with the failed read skips the image at {image}: {recoveries:?}"
    );
    assert!(
        !fixture
            .executor
            .rejected_automatic_snapshots(agent)
            .await?
            .contains(&image),
        "a later start can use the image"
    );
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// The history of an executor that takes images in flight replays on one that takes them only
/// between the invocations.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_history_with_images_in_flight_replays_without_the_setting(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialSleeper",
        frequent_images,
    )
    .await?;
    let (result, _image) = finish_run_with_image(&fixture).await?;
    fixture
        .assert_full_replay_with(frequent_images_at_idle, &[result])
        .await?;
    Ok(())
}

/// The history of an executor that takes images only between the invocations replays on one that
/// takes them in flight.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_history_without_images_in_flight_replays_with_the_setting(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialSleeper",
        frequent_images_at_idle,
    )
    .await?;
    let result = fixture
        .spawn("run", data_value!(40u64, 1500u64, 1u32))
        .await??
        .into_typed::<String>()?;
    assert_run(&result, 40, 1500, 1);
    let oplog = fixture
        .executor
        .wait_for_oplog(
            &fixture.worker_id,
            IMAGE_TIMEOUT,
            "the image after the run",
            |oplog| {
                let finished = oplog.last_index_of(|entry| {
                    matches!(entry, PublicOplogEntry::AgentInvocationFinished(_))
                });
                oplog.snapshot_indexes().last().copied() > finished
            },
        )
        .await?;
    assert_eq!(images_in_flight(&oplog), []);
    fixture
        .assert_full_replay_with(frequent_images, &[result])
        .await?;
    Ok(())
}

/// The images cannot be read at the next start, so the invocation continues from a full replay.
/// The suspension after it writes another image, which the start after that restores.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_unavailable_image_in_flight_is_skipped(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialSleeper",
        images_at_suspension,
    )
    .await?;
    let run = fixture.spawn("run", data_value!(40u64, 10_000u64, 1u32));
    let unavailable = fixture.image_in_flight(1).await?;
    *fixture.image_storage.unavailable.lock().unwrap() = fixture.image_payloads().await;
    fixture
        .executor
        .wait_for_status(&fixture.worker_id, AgentStatus::Suspended, IMAGE_TIMEOUT)
        .await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    recoveries(&mut events);
    fixture.executor.resume(&fixture.worker_id, false).await?;
    let oplog = fixture
        .executor
        .wait_for_oplog(
            &fixture.worker_id,
            IMAGE_TIMEOUT,
            "the image of the second suspension",
            |oplog| images_in_flight(oplog).len() == 2,
        )
        .await?;
    let restored = recoveries(&mut events)
        .into_iter()
        .filter(|(_, error)| error.is_none())
        .collect::<Vec<_>>();
    assert_eq!(restored, [], "no image could be read");

    let result = run.await??.into_typed::<String>()?;
    assert_run(&result, 40, 10_000, 1);
    fixture.assert_requested_once(&["before", "after-0"]);
    let next = first_recovery(&mut events).await?;
    assert!(next > unavailable);
    assert_eq!(next, images_in_flight(&oplog)[1]);
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// Runs `SerialSleeper.run` with one pair of timers to its end and gives its result and the index
/// of the first image taken in the timers.
async fn finish_run_with_image(fixture: &InFlightFixture) -> anyhow::Result<(String, OplogIndex)> {
    let result = fixture
        .spawn("run", data_value!(40u64, 1500u64, 1u32))
        .await??
        .into_typed::<String>()?;
    assert_run(&result, 40, 1500, 1);
    fixture.assert_requested_once(&["before", "after-0"]);
    Ok((result, fixture.image_in_timer().await?))
}

/// Checks that `again` is a second end of the run `first` from the timers on: the parts from
/// before the timers are the same, and the request after them went out again.
fn assert_run_again_from_timers(first: &str, again: &[String]) {
    let [again] = again else {
        panic!("one finished run: {again:?}")
    };
    let before_timers = |result: &str| result.split(';').next().unwrap().to_string();
    assert_eq!(before_timers(again), before_timers(first));
    assert!(
        again.contains(";(1500, 3000)[after-0#2] "),
        "the run waited for the timers and sent the last request again: {again}"
    );
}

/// A revert to the image drops the end of the run. The run continues from the image.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_revert_to_an_image_in_flight_continues_from_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialSleeper",
        frequent_images,
    )
    .await?;
    let (first, image) = finish_run_with_image(&fixture).await?;
    fixture.revert_to(image).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;

    assert_run_again_from_timers(&first, &fixture.finished().await?);
    assert_eq!(first_recovery(&mut events).await?, image);
    Ok(())
}

/// A revert to the entry before the image drops the image too. The run continues from a replay of
/// the entries that are left.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_revert_to_before_an_image_in_flight_does_not_use_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialSleeper",
        frequent_images,
    )
    .await?;
    let (first, image) = finish_run_with_image(&fixture).await?;
    fixture.revert_to(image.previous()).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;

    assert_run_again_from_timers(&first, &fixture.finished().await?);
    let later = recoveries(&mut events);
    assert!(
        later.iter().all(|(record, _)| *record != image),
        "no start uses the reverted image at {image}: {later:?}"
    );
    Ok(())
}

/// A fork at the image has the run in flight. The image is bound to the source, so the fork
/// rejects it and replays its history, and then ends the run itself. The source keeps its own end.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_fork_at_an_image_in_flight_replays_its_history(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialSleeper",
        frequent_images,
    )
    .await?;
    let (first, image) = finish_run_with_image(&fixture).await?;
    let fork = fixture
        .executor
        .fork_worker(&fixture.worker_id, image)
        .await?;
    let mut events = fixture.executor.capture_output(&fork).await?;
    let again = crate::agent::invoke_and_await_agent_by_id(
        &fixture.executor,
        &fixture.component,
        &fork,
        None,
        "finished",
        data_value!(),
    )
    .await?
    .into_typed::<Vec<String>>()?;
    assert_run_again_from_timers(&first, &again);
    let recoveries = recoveries(&mut events);
    assert!(
        matches!(&recoveries[..], [(record, Some(_)), ..] if *record == image)
            && recoveries.iter().all(|(_, error)| error.is_some()),
        "the fork restores no image of its source: {recoveries:?}"
    );
    assert_eq!(fixture.finished().await?, [first]);
    Ok(())
}

/// An automatic update arrives while the invocation is in an image. The start of an automatic update
/// selects no runtime image, so the new revision replays the full history, and the invocation ends
/// there.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_automatic_update_replays_an_invocation_that_an_image_holds(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialSleeper",
        frequent_images,
    )
    .await?;
    let run = fixture.spawn("run", data_value!(40u64, 4000u64, 1u32));
    let image = fixture.image_in_flight(1).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    let target = fixture
        .executor
        .update_component(&fixture.component.id, &host_api_tests.wasm_name)
        .await?;
    fixture
        .executor
        .auto_update_worker(&fixture.worker_id, target.revision, false)
        .await?;

    let result = run.await??.into_typed::<String>()?;
    assert_run(&result, 40, 4000, 1);
    fixture.assert_requested_once(&["before", "after-0"]);
    fixture
        .executor
        .wait_for_component_revision(&fixture.worker_id, target.revision, IMAGE_TIMEOUT)
        .await?;
    let used = recoveries(&mut events);
    assert!(
        used.iter().all(|(record, _)| *record != image),
        "the update does not use the image: {used:?}"
    );
    assert_eq!(fixture.finished().await?, [result]);
    fixture.assert_settled().await
}
