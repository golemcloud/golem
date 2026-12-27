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
use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::Path;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use axum::routing::{any, get};
use futures::StreamExt;
use golem_api_grpc::proto::golem::worker::LogEvent;
use golem_common::base_model::caller::Caller;
use golem_common::model::agent::{
    ParsedAgentKey, RevertToOplogIndex, RevertWorkerTarget, SnapshotKind,
};
use golem_common::model::card::parse_polymorphic_permission;
use golem_common::model::component::ComponentDto;
use golem_common::model::durable_stream::{
    DURABLE_STREAM_FORMAT_VERSION, StreamAttachmentControlOperation,
    StreamAttachmentControlRequest, StreamForkCutRecord, StreamSessionRecord,
};
use golem_common::model::oplog::{
    AgentError, DurableStreamEventSummary, FinishedResult, OplogEntry, OplogIndex, OplogPayload,
    PayloadId, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
    PublicSnapshotState, RuntimeImageOpenEntries, SnapshotState,
};
use golem_common::model::regions::OplogRegion;
use golem_common::model::{
    AgentEvent, AgentStatus, IdempotencyKey, InvocationId, OwnedAgentId, PromiseId,
};
use golem_common::schema::{FromSchema, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_schema::model::CardId;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::storage::blob::{BlobStorageNamespace, NormalizedBlobPath};
use golem_test_framework::dsl::{AgentResult, TestDsl, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{OplogShape, OplogView};
use golem_worker_executor::services::golem_config::{GolemConfig, SnapshotPolicy};
use golem_worker_executor::services::resource_limits::ResourceLimits;
use golem_worker_executor::services::rpc::{DurableStreamRemoteError, Rpc, RpcError};
use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
use golem_worker_executor::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use golem_worker_executor_test_utils::blob_storage_decorator::{
    BlobStorageDecorator, BlobStorageInner, WrappedBlobStorage,
};
use golem_worker_executor_test_utils::rpc_decorator::RpcDecorator;
use golem_worker_executor_test_utils::{
    EmulatedWorkerService, LastUniqueId, PrecompiledComponent, Teardown, TestContext,
    TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies,
    WorkerServiceOptions, assert_worker_error, fixed_invocation_limits, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
    /// Each read of this payload takes [`SLOW_READ`].
    slow: Mutex<Option<PayloadId>>,
    slow_reads: AtomicUsize,
}

#[derive(Debug)]
struct UploadGate {
    entered: oneshot::Sender<()>,
    released: oneshot::Receiver<()>,
}

fn is_one_of(path: &NormalizedBlobPath<'_>, payloads: &[PayloadId]) -> bool {
    let name = path.to_path_buf().to_string_lossy().into_owned();
    payloads
        .iter()
        .any(|payload| name.contains(&payload.to_string()))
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
        is_one_of(path, &self.unavailable.lock().unwrap())
    }

    fn is_slow(&self, path: &NormalizedBlobPath<'_>) -> bool {
        is_one_of(path, self.slow.lock().unwrap().as_slice())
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
        if is_image && self.is_slow(path) {
            self.slow_reads.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(SLOW_READ).await;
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

/// The bytes that the peer sends at once in a slow body, and the pause before each of them.
const BODY_CHUNK: usize = 1000;
const BODY_PAUSE: Duration = Duration::from_millis(400);

/// The bytes of a slow body. No two chunks of it are equal.
fn slow_body_bytes(chunks: usize) -> Vec<u8> {
    (0..chunks * BODY_CHUNK)
        .map(|index| (index as u32).wrapping_mul(2_654_435_761).to_be_bytes()[0])
        .collect()
}

/// Sends a slow body, and counts the request by the offset that a `Range` header asks for. The
/// body starts there if the peer honors the header, else at its first byte.
fn slow_body(
    chunks: usize,
    honors_range: bool,
    headers: &HeaderMap,
    requests: &Requests,
) -> Response {
    let offset = headers.get(header::RANGE).map(|range| {
        range
            .to_str()
            .ok()
            .and_then(|range| range.strip_prefix("bytes="))
            .and_then(|range| range.strip_suffix('-'))
            .and_then(|offset| offset.parse::<usize>().ok())
            .expect("an open range of bytes")
    });
    *requests
        .lock()
        .unwrap()
        .entry(format!("slow-body@{}", offset.unwrap_or(0)))
        .or_default() += 1;
    let offset = offset.filter(|_| honors_range);
    let body = Bytes::from(slow_body_bytes(chunks));
    let length = body.len();
    let rest = body.slice(offset.unwrap_or(0)..);
    let parts = (0..rest.len())
        .step_by(BODY_CHUNK)
        .map(|start| rest.slice(start..rest.len().min(start + BODY_CHUNK)))
        .collect::<Vec<_>>();
    let parts = futures::stream::iter(parts).then(|part| async move {
        tokio::time::sleep(BODY_PAUSE).await;
        Ok::<_, std::convert::Infallible>(part)
    });
    let response = match offset {
        None => Response::builder(),
        Some(offset) => Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(
                header::CONTENT_RANGE,
                format!("bytes {offset}-{}/{length}", length - 1),
            ),
    };
    response.body(Body::from_stream(parts)).unwrap()
}

/// The result of `read_body_slowly` for a slow body.
fn slow_body_result(chunks: usize) -> String {
    let body = slow_body_bytes(chunks);
    let checksum = body.iter().fold(0, |sum: u64, byte| {
        sum.wrapping_mul(1_099_511_628_211)
            .wrapping_add(u64::from(*byte) + 1)
    });
    format!("{} {} {checksum:x}", heap_checksum(1), body.len())
}

/// How long the peer waits before a slow answer.
const ANSWER_PAUSE: Duration = Duration::from_secs(3);

/// Answers a question late, and counts it by its idempotency key.
async fn slow_answer(headers: HeaderMap, question: String, requests: Requests) -> String {
    let key = headers["idempotency-key"].to_str().unwrap().to_string();
    *requests.lock().unwrap().entry(key).or_default() += 1;
    tokio::time::sleep(ANSWER_PAUSE).await;
    format!("<{question}>")
}

/// What an executor of the fixture starts with.
#[derive(Clone)]
struct ExecutorSettings {
    /// Changes the configuration, in which the executor takes images in flight.
    configure: fn(&mut GolemConfig),
    resource_limits: Option<Arc<dyn ResourceLimits>>,
    image_storage: Arc<ImageStorage>,
    index_faults: KeyValueStorageFaults,
    worker_service: EmulatedWorkerService,
}

impl ExecutorSettings {
    fn overrides(&self) -> TestExecutorOverrides {
        let configure = self.configure;
        let index_faults = self.index_faults.clone();
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new(move |storage| {
                Arc::new(FaultInjectingKeyValueStorage::new(
                    storage,
                    index_faults.clone(),
                ))
            })),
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

/// The period of [`images_each_second`].
const SECOND: Duration = Duration::from_secs(1);

/// A period next to which the time that one image takes is short.
fn images_each_second(config: &mut GolemConfig) {
    config.oplog.default_snapshotting = SnapshotPolicy::Periodic { period: SECOND };
}

/// The longest time from the start of an invocation to its result, with [`short_invocations`].
const INVOCATION_LIMIT: Duration = Duration::from_secs(3);

/// Longer than [`INVOCATION_LIMIT`].
const SLOW_READ: Duration = Duration::from_secs(5);

/// As [`frequent_images`], with a limit for each invocation. The payloads are in the blob storage.
fn short_invocations(config: &mut GolemConfig) {
    frequent_images(config);
    config.limits.max_invocation_duration = Some(INVOCATION_LIMIT);
    config.oplog.max_payload_size = 1;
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
    let slow_bodies = requests.clone();
    let whole_bodies = requests.clone();
    let slow_answers = requests.clone();
    let peer = LocalHttpServer::serve(
        Router::new()
            .route(
                "/pause/{millis}",
                get(|Path(millis): Path<u64>| async move {
                    tokio::time::sleep(Duration::from_millis(millis)).await;
                    "paused"
                }),
            )
            .route(
                "/slow-answer",
                any(move |headers: HeaderMap, question: String| {
                    slow_answer(headers, question, slow_answers)
                }),
            )
            .route(
                "/{tag}",
                get(move |Path(tag): Path<String>| async move {
                    let mut counted = counted.lock().unwrap();
                    let count = counted.entry(tag.clone()).or_default();
                    *count += 1;
                    format!("[{tag}#{count}]")
                }),
            )
            .route(
                "/slow-body/{chunks}",
                get(
                    move |Path(chunks): Path<usize>, headers: HeaderMap| async move {
                        slow_body(chunks, true, &headers, &slow_bodies)
                    },
                ),
            )
            .route(
                "/slow-body-without-range/{chunks}",
                get(
                    move |Path(chunks): Path<usize>, headers: HeaderMap| async move {
                        slow_body(chunks, false, &headers, &whole_bodies)
                    },
                ),
            ),
    )
    .await?;
    let context = TestContext::new(last_unique_id);
    let image_storage = Arc::new(ImageStorage::default());
    // It resumes the forks of the agent.
    let worker_service = EmulatedWorkerService::start(WorkerServiceOptions::default()).await?;
    let settings = ExecutorSettings {
        configure,
        resource_limits,
        image_storage: image_storage.clone(),
        index_faults: KeyValueStorageFaults::default(),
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

    /// Waits for an image with `invocations` invocations in flight, one of which returned its result,
    /// and at least one host call, and gives its index.
    async fn image_after_return(&self, invocations: usize) -> anyhow::Result<OplogIndex> {
        let image = |oplog: &[PublicOplogEntryWithIndex]| {
            oplog
                .iter()
                .find(|image| {
                    open_entries(image).is_some_and(|open| {
                        let results = oplog
                            .iter()
                            .filter(|entry| open.invocations.contains(&entry.oplog_index))
                            .filter(|entry| is_result(entry))
                            .count();
                        results == 1
                            && open.invocations.len() == invocations + 1
                            && !open.calls.is_empty()
                    })
                })
                .map(|image| image.oplog_index)
        };
        let oplog = self
            .executor
            .wait_for_oplog(
                &self.worker_id,
                IMAGE_TIMEOUT,
                format!("an image with {invocations} invocations, one of them returned"),
                |oplog| image(oplog).is_some(),
            )
            .await?;
        Ok(image(&oplog).expect("the awaited image"))
    }

    /// Waits until each invocation that returned a result has settled.
    async fn assert_walkers_settled(&self) -> anyhow::Result<()> {
        self.executor
            .wait_for_oplog(
                &self.worker_id,
                IMAGE_TIMEOUT,
                "the end of the background work",
                |oplog| {
                    let settled = oplog
                        .iter()
                        .filter(|entry| {
                            matches!(entry.entry, PublicOplogEntry::AgentInvocationSettled(_))
                        })
                        .count();
                    settled == oplog.iter().filter(|entry| is_result(entry)).count()
                },
            )
            .await?;
        Ok(())
    }

    /// Waits for an image with one invocation that waits for a timer, and gives its index.
    async fn image_in_timer(&self) -> anyhow::Result<OplogIndex> {
        self.image_in_call_after(OplogIndex::NONE, "monotonic-clock")
            .await
    }

    /// Waits for an image after `index` that holds a call of `function`, and gives its index.
    async fn image_in_call_after(
        &self,
        index: OplogIndex,
        function: &str,
    ) -> anyhow::Result<OplogIndex> {
        let holds_call = |oplog: &[PublicOplogEntryWithIndex]| {
            oplog
                .iter()
                .filter(|image| image.oplog_index > index)
                .find_map(|image| {
                    let calls = &open_entries(image)?.calls;
                    oplog
                        .iter()
                        .any(|entry| {
                            calls.contains(&entry.oplog_index)
                                && matches!(&entry.entry, PublicOplogEntry::Start(start)
                                    if start.function_name.contains(function))
                        })
                        .then_some(image.oplog_index)
                })
        };
        let oplog = self
            .executor
            .wait_for_oplog(
                &self.worker_id,
                IMAGE_TIMEOUT,
                format!("an image that holds a call of {function}"),
                |oplog| holds_call(oplog).is_some(),
            )
            .await?;
        Ok(holds_call(&oplog).expect("the awaited image"))
    }

    /// Waits for an image with one invocation that waits for no host call, and gives its index.
    async fn image_without_calls(&self) -> anyhow::Result<OplogIndex> {
        let image = |oplog: &[PublicOplogEntryWithIndex]| {
            oplog
                .iter()
                .find(|entry| {
                    open_entries(entry)
                        .is_some_and(|open| open.invocations.len() == 1 && open.calls.is_empty())
                })
                .map(|entry| entry.oplog_index)
        };
        let oplog = self
            .executor
            .wait_for_oplog(
                &self.worker_id,
                IMAGE_TIMEOUT,
                "an image with an invocation and no call",
                |oplog| image(oplog).is_some(),
            )
            .await?;
        Ok(image(&oplog).expect("the awaited image"))
    }

    /// Waits until the agent suspended `suspensions` times and is suspended.
    async fn suspended(&self, suspensions: usize) -> anyhow::Result<()> {
        self.executor
            .wait_for_oplog(
                &self.worker_id,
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
        self.executor
            .wait_for_status(&self.worker_id, AgentStatus::Suspended, IMAGE_TIMEOUT)
            .await?;
        Ok(())
    }

    /// Waits for an image that holds an open response body, and gives its index. The guest has at
    /// least `chunks` chunks. It waits for the next one, or it waits for a timer and read less
    /// than `reads_per_chunk` pieces of its last one.
    async fn image_in_body_read(
        &self,
        chunks: usize,
        reads_per_chunk: Option<usize>,
    ) -> anyhow::Result<OplogIndex> {
        let holds_body = |oplog: &[PublicOplogEntryWithIndex]| {
            let starts = |entry: &PublicOplogEntryWithIndex, function: &str| {
                matches!(&entry.entry, PublicOplogEntry::Start(start)
                    if start.function_name.ends_with(function))
            };
            oplog.iter().enumerate().find_map(|(position, image)| {
                let calls = &open_entries(image)?.calls;
                let is_open = oplog[..position].iter().any(|entry| {
                    calls.contains(&entry.oplog_index) && starts(entry, "consume-body")
                });
                let (waiting, read) = oplog[..position]
                    .iter()
                    .filter(|entry| starts(entry, "consume-body-chunk"))
                    .partition::<Vec<_>, _>(|entry| calls.contains(&entry.oplog_index));
                let is_wanted = match (reads_per_chunk, read.last()) {
                    (None, _) => waiting.len() == 1,
                    // A timer follows each read.
                    (Some(reads), Some(last)) => {
                        let timers = oplog[..position].iter().filter(|entry| {
                            entry.oplog_index > last.oplog_index && starts(entry, "wait-for")
                        });
                        waiting.is_empty() && (1..reads).contains(&timers.count())
                    }
                    (Some(_), None) => false,
                };
                (is_open && read.len() >= chunks && is_wanted).then_some(image.oplog_index)
            })
        };
        let oplog = self
            .executor
            .wait_for_oplog(
                &self.worker_id,
                IMAGE_TIMEOUT,
                "an image in the read of a response body",
                |oplog| holds_body(oplog).is_some(),
            )
            .await?;
        Ok(holds_body(&oplog).expect("the awaited image"))
    }

    /// Waits for an image that holds a durable stream of which the guest has at least `items`
    /// items, and gives its index. The guest waits for the next item, or with `at_end`, it read the
    /// end of the stream, but not its outcome, and waits for a timer.
    async fn image_in_item_read(&self, items: usize, at_end: bool) -> anyhow::Result<OplogIndex> {
        let holds_stream = |oplog: &[PublicOplogEntryWithIndex]| {
            (0..oplog.len())
                .find(|position| is_image_in_item_read(oplog, *position, items, at_end))
                .map(|position| oplog[position].oplog_index)
        };
        let oplog = self
            .executor
            .wait_for_oplog(
                &self.worker_id,
                IMAGE_TIMEOUT,
                "an image in the read of a durable stream",
                |oplog| holds_stream(oplog).is_some(),
            )
            .await?;
        Ok(holds_stream(&oplog).expect("the awaited image"))
    }

    /// Calls `send_items` of the walkers `source`, which calls `read_items` of the agent.
    fn spawn_send_items(&self, items: u32, millis: u64) -> JoinHandle<anyhow::Result<AgentResult>> {
        self.executor.spawn_invoke_and_await_with_key(
            &self.component,
            &agent_key!("OverlappingWalkers", "source"),
            &IdempotencyKey::fresh(),
            "send_items",
            data_value!("in-flight", items, millis),
        )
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

    /// The shared log of the walkers.
    async fn log(&self) -> anyhow::Result<Vec<String>> {
        self.executor
            .invoke_and_await_typed::<Vec<String>>(
                &self.component,
                &self.agent_id,
                "log",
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
    /// replays its whole history. The start can restore only an image from before the first one with
    /// an invocation in flight: an agent without a heap has images in the oplog itself. Checks that
    /// this replay accepts the entries that the starts from images wrote, and gives the results
    /// `finished`. Returns the fixture with the replayed agent.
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
        let first_in_flight = self
            .oplog()
            .await?
            .iter()
            .find(|entry| open_entries(entry).is_some_and(|open| !open.invocations.is_empty()))
            .map(|entry| entry.oplog_index);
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
            (first_in_flight.is_none() || recoveries.iter().any(|(_, error)| error.is_some()))
                && recoveries.iter().all(|(index, error)| {
                    error.is_some() || first_in_flight.is_none_or(|first| *index < first)
                }),
            "the start tried the images, and restored none with an invocation in flight: \
             {recoveries:?}"
        );
        Ok(self)
    }
}

/// What the guest has read of its durable streams.
#[derive(Default)]
struct Consumed {
    items: usize,
    terminals: usize,
    outcomes: usize,
}

fn consumed(oplog: &[PublicOplogEntryWithIndex]) -> Consumed {
    let mut consumed = Consumed::default();
    for (_, record) in session_records(oplog) {
        match record {
            StreamSessionRecord::ConsumerItemValue(_) => consumed.items += 1,
            StreamSessionRecord::ConsumerTerminal(_) => consumed.terminals += 1,
            StreamSessionRecord::ConsumerOutcome(_) => consumed.outcomes += 1,
            _ => {}
        }
    }
    consumed
}

/// How many items the guest read from each stream, in the order of their first items.
fn items_by_reader(oplog: &[PublicOplogEntryWithIndex]) -> Vec<usize> {
    let mut readers = Vec::new();
    for (_, record) in session_records(oplog) {
        if let StreamSessionRecord::ConsumerItemValue(item) = record {
            let reader = (item.session_key, item.reader_id);
            match readers.iter_mut().find(|(other, _)| *other == reader) {
                Some((_, items)) => *items += 1,
                None => readers.push((reader, 1)),
            }
        }
    }
    readers.into_iter().map(|(_, items)| items).collect()
}

/// How many timers of the guest ended. A timer that the guest dropped before is not among them.
fn ended_timers(oplog: &[PublicOplogEntryWithIndex]) -> usize {
    let timers = oplog
        .iter()
        .filter(|entry| is_timer(entry))
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::End(end) if timers.contains(&end.start_index))
        })
        .count()
}

fn is_timer(entry: &PublicOplogEntryWithIndex) -> bool {
    matches!(&entry.entry, PublicOplogEntry::Start(start)
        if start.function_name.ends_with("wait-for"))
}

fn session_records(
    oplog: &[PublicOplogEntryWithIndex],
) -> impl Iterator<Item = (OplogIndex, StreamSessionRecord)> {
    oplog.iter().filter_map(|entry| match &entry.entry {
        PublicOplogEntry::StreamSession(session) => {
            let record = StreamSessionRecord::from_value(session.record.value()).ok()?;
            Some((entry.oplog_index, record))
        }
        _ => None,
    })
}

/// The entries of the items that the guest read.
fn item_indexes(oplog: &[PublicOplogEntryWithIndex]) -> Vec<OplogIndex> {
    session_records(oplog)
        .filter(|(_, record)| matches!(record, StreamSessionRecord::ConsumerItemValue(_)))
        .map(|(index, _)| index)
        .collect()
}

fn position_of(oplog: &[PublicOplogEntryWithIndex], index: OplogIndex) -> usize {
    oplog
        .iter()
        .position(|entry| entry.oplog_index == index)
        .expect("the entry is in the oplog")
}

/// Whether the entry at `position` is an image as [`InFlightFixture::image_in_item_read`] awaits it.
fn is_image_in_item_read(
    oplog: &[PublicOplogEntryWithIndex],
    position: usize,
    items: usize,
    at_end: bool,
) -> bool {
    let Some(open) = open_entries(&oplog[position]) else {
        return false;
    };
    let read = consumed(&oplog[..position]);
    let is_wanted = if at_end {
        read.terminals == 1 && read.outcomes == 0 && !open.calls.is_empty()
    } else {
        read.terminals == 0 && open.calls.is_empty()
    };
    open.invocations.len() == 1 && read.items >= items && is_wanted
}

/// Whether the entry records the result of an invocation.
fn is_result(entry: &PublicOplogEntryWithIndex) -> bool {
    matches!(
        entry.entry,
        PublicOplogEntry::AgentInvocationFinished(_) | PublicOplogEntry::AgentInvocationFailed(_)
    )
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

/// The recoveries of the agent, also those before the subscription to `events`: the record of each,
/// and the error of one that failed.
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
    assert_eq!(
        fixture.log().await?,
        log,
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
    fixture.suspended(1).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.resume(&fixture.worker_id, false).await?;
    fixture.suspended(2).await?;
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

/// The invocation reads a response body in `pieces` bytes with a pause of `millis` when the image
/// is taken. After the crash it reads the rest of the body from a new request, which starts after
/// the bytes that the guest has, and gets every byte once.
async fn assert_body_continues_from_an_image(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    host_api_tests: &PrecompiledComponent,
    path: &str,
    piece: u32,
    millis: u64,
    await_transmission: bool,
) -> anyhow::Result<()> {
    const CHUNKS: usize = 12;
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    let read = fixture.spawn(
        "read_body_slowly",
        data_value!(
            format!("{path}/{CHUNKS}"),
            piece,
            millis,
            await_transmission
        ),
    );
    let reads_per_chunk = (millis > 0).then(|| BODY_CHUNK.div_ceil(piece as usize));
    let image = fixture.image_in_body_read(3, reads_per_chunk).await?;

    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let result = read.await??.into_typed::<String>()?;
    assert_eq!(result, slow_body_result(CHUNKS));
    assert!(
        first_recovery(&mut events).await? >= image,
        "the start after the crash used an image taken while the body was open"
    );
    let requests = fixture.requests.lock().unwrap().clone();
    let resumed = requests
        .iter()
        .filter(|(tag, _)| *tag != "slow-body@0")
        .map(|(tag, count)| {
            let offset = tag.trim_start_matches("slow-body@").parse::<usize>();
            (offset.unwrap(), *count)
        })
        .collect::<Vec<_>>();
    assert_eq!(requests.get("slow-body@0"), Some(&1));
    assert!(
        matches!(resumed[..], [(offset, 1)] if offset >= 3 * BODY_CHUNK),
        "one request continues the body after the bytes that the guest has: {resumed:?}"
    );
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// The guest waits for the next chunk of the body when the image is taken.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_waiting_body_read_continues_from_an_image_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_body_continues_from_an_image(
        deps,
        last_unique_id,
        host_api_tests,
        "slow-body",
        4096,
        0,
        false,
    )
    .await
}

/// The peer sends the whole body again, and the host skips the bytes that the guest has.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_body_read_continues_from_an_image_when_the_peer_ignores_the_range(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_body_continues_from_an_image(
        deps,
        last_unique_id,
        host_api_tests,
        "slow-body-without-range",
        4096,
        0,
        false,
    )
    .await
}

/// The guest waits for a timer and has only a part of a chunk when the image is taken. It also
/// waits for the transmission of the request.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_partly_read_body_chunk_continues_from_an_image_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_body_continues_from_an_image(
        deps,
        last_unique_id,
        host_api_tests,
        "slow-body",
        300,
        300,
        true,
    )
    .await
}

/// The guest waits with an unread transmission future whose result no entry has. A replay does not
/// transmit the request again, and takes the result from how the guest ended the request body. An
/// image that keeps the result of the network would give the guest another one, so there is none
/// of this wait.
async fn assert_unread_transmission_is_as_in_a_replay(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    host_api_tests: &PrecompiledComponent,
    https: bool,
    failed_trailers: bool,
    is_success: bool,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    let run = fixture.spawn(
        "await_transmission_after_timer",
        data_value!(https, failed_trailers, 4000u64),
    );
    let sent = |oplog: &[PublicOplogEntryWithIndex]| {
        let send = oplog.iter().find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.function_name.contains("client::send"))
        })?;
        oplog
            .iter()
            .find(|entry| {
                matches!(&entry.entry, PublicOplogEntry::End(end)
                    if end.start_index == send.oplog_index)
            })
            .map(|entry| entry.oplog_index)
    };
    let oplog = fixture
        .executor
        .wait_for_oplog(
            &fixture.worker_id,
            IMAGE_TIMEOUT,
            "the end of the send",
            |oplog| sent(oplog).is_some(),
        )
        .await?;
    let sent = sent(&oplog).expect("the awaited end of the send");
    // Several images are due in this time.
    tokio::time::sleep(IMAGE_PERIOD * 6).await;
    let oplog = fixture.oplog().await?;
    let images_of_the_wait = oplog
        .iter()
        .filter(|entry| entry.oplog_index > sent && open_entries(entry).is_some())
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(images_of_the_wait, []);
    assert!(!run.is_finished(), "the crash interrupts the wait");
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let result = run.await??.into_typed::<String>()?;
    assert_eq!(result, format!("{} {is_success}", heap_checksum(1)));
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_unread_transmission_error_does_not_come_back_from_an_image(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_unread_transmission_is_as_in_a_replay(
        deps,
        last_unique_id,
        host_api_tests,
        true,
        false,
        true,
    )
    .await
}

/// The peer got the request, but the guest ended its body with an error that is not sent.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_unread_transmission_success_does_not_hide_an_error_of_the_body(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_unread_transmission_is_as_in_a_replay(
        deps,
        last_unique_id,
        host_api_tests,
        false,
        true,
        false,
    )
    .await
}

/// The host does not send the contents of a `GET`. It takes one write of them, and the guest's
/// second one waits until the request is over.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn contents_that_are_not_sent_hold_the_guest_back(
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
    let result = fixture
        .spawn(
            "write_unsent_contents",
            data_value!("slow-answer".to_string(), 1000u64),
        )
        .await??
        .into_typed::<String>()?;
    assert_eq!(result, format!("{} 1 <>", heap_checksum(1)));
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// The invocation waits for the response of a send when the image is taken. After the crash the
/// recorded request goes out again, with its body and its idempotency key.
async fn assert_waiting_send_continues_from_an_image(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    host_api_tests: &PrecompiledComponent,
    question: Option<&str>,
    has_length: bool,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    let ask = fixture.spawn(
        "ask",
        data_value!(
            "slow-answer".to_string(),
            question.map(str::to_string),
            has_length
        ),
    );
    let image = fixture
        .image_in_call_after(OplogIndex::NONE, "client::send")
        .await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let result = ask.await??.into_typed::<String>()?;
    assert_eq!(
        result,
        format!("{} <{}>", heap_checksum(1), question.unwrap_or_default())
    );
    assert!(first_recovery(&mut events).await? >= image);
    let fixture = fixture.assert_full_replay_gives(&[result]).await?;
    assert_eq!(
        fixture
            .requests
            .lock()
            .unwrap()
            .values()
            .collect::<Vec<_>>(),
        [&2],
        "the peer got the request again with the same key, and no third time"
    );
    Ok(())
}

/// An invocation that sends requests without a pause does not keep the image of a longer wait
/// from being taken: images come at about their period.
#[test]
#[timeout("240s")]
#[tracing::instrument]
async fn requests_without_a_pause_do_not_hold_up_images(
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
        images_each_second,
    )
    .await?;
    const WALK: Duration = Duration::from_secs(14);
    let walk = fixture.spawn(
        "walk",
        data_value!("slow", 1u64, WALK.as_millis() as u64, 1u32),
    );
    let requests = fixture
        .spawn(
            "requests_until_a_walk_finished",
            data_value!("pause/30".to_string()),
        )
        .await??
        .into_typed::<u32>()?;
    walk.await??;
    let oplog = fixture.oplog().await?;
    let images = oplog
        .iter()
        .filter(|entry| open_entries(entry).is_some_and(|open| open.invocations.len() == 2))
        .count();
    println!("{images} images with both invocations in {WALK:?}, with {requests} requests");
    assert!(
        images as u64 >= WALK.as_secs() / SECOND.as_secs() / 2,
        "{images} images in {WALK:?}, with {requests} requests"
    );
    Ok(())
}

/// The guest dropped the future of the transmission.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_request_without_a_response_is_sent_again_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_waiting_send_continues_from_an_image(deps, last_unique_id, host_api_tests, None, false)
        .await
}

/// The HTTP client stops reading a request body after the length in its header.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_request_body_with_a_length_is_sent_again_from_an_image_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_waiting_send_continues_from_an_image(
        deps,
        last_unique_id,
        host_api_tests,
        Some("a question"),
        true,
    )
    .await
}

/// The guest awaits the transmission beside the response.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_request_body_is_sent_again_from_an_image_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_waiting_send_continues_from_an_image(
        deps,
        last_unique_id,
        host_api_tests,
        Some("a question"),
        false,
    )
    .await
}

/// One image holds an unread response and an unread transmission future, and a later one holds an
/// unread trailers future. The agent crashes after each of them.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn unread_http_futures_continue_from_images_after_crashes(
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
    let read = fixture.spawn("read_in_stages", data_value!("stages".to_string(), 3000u64));
    let response = fixture.image_in_timer().await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;
    assert!(first_recovery(&mut events).await? >= response);

    let consumes_body = |entry: &&PublicOplogEntryWithIndex| {
        matches!(&entry.entry, PublicOplogEntry::Start(start)
            if start.function_name.ends_with("consume-body"))
    };
    let oplog = fixture
        .executor
        .wait_for_oplog(
            &fixture.worker_id,
            IMAGE_TIMEOUT,
            "the consume-body call",
            |oplog| oplog.iter().any(|entry| consumes_body(&entry)),
        )
        .await?;
    let consumed = oplog.iter().find(consumes_body).unwrap().oplog_index;
    let trailers = fixture
        .image_in_call_after(consumed, "monotonic-clock")
        .await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;
    assert!(first_recovery(&mut events).await? >= trailers);

    let result = read.await??.into_typed::<String>()?;
    assert_eq!(
        result,
        format!("{} [stages#2]", heap_checksum(1)),
        "the restored response is requested again when the guest reads it"
    );
    let fixture = fixture.assert_full_replay_gives(&[result]).await?;
    assert_eq!(
        *fixture.requests.lock().unwrap(),
        BTreeMap::from([("stages".to_string(), 2)]),
        "the body from before the second image is not requested again"
    );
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

/// The guest waits for the cancel request when the image is taken, and gets it after the crash.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_wait_for_a_cancel_request_continues_from_an_image_after_a_crash(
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
        spawn_cancellable(&fixture, "wait_for_cancel_around_timer", 300).await?;
    let image = fixture.image_without_calls().await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;
    assert!(first_recovery(&mut events).await? >= image);
    assert_cancel_ends_the_wait(fixture, waiting, invocation).await
}

/// Cancels the invocation `waiting` of `wait_for_cancel_around_timer`, which then finishes after
/// one delivery.
async fn assert_cancel_ends_the_wait(
    fixture: InFlightFixture,
    waiting: JoinHandle<anyhow::Result<AgentResult>>,
    invocation: InvocationId,
) -> anyhow::Result<()> {
    assert_eq!(cancel_deliveries(&fixture).await, []);
    assert!(
        fixture
            .executor
            .cancel_invocation(&fixture.worker_id, &invocation)
            .await?
    );
    let result = waiting.await??.into_typed::<String>()?;
    assert_eq!(
        result,
        format!("{} cancelled around the timer", heap_checksum(1))
    );
    assert_eq!(cancel_deliveries(&fixture).await.len(), 1);
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// The agent suspends while the guest waits for the cancel request, also after a start from the
/// image of its suspension.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_wait_for_a_cancel_request_suspends_again_after_a_start_from_its_image(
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
    let (waiting, invocation) =
        spawn_cancellable(&fixture, "wait_for_cancel_around_timer", 300).await?;
    fixture.suspended(1).await?;
    let image = fixture.image_without_calls().await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.resume(&fixture.worker_id, false).await?;
    fixture.suspended(2).await?;
    assert_eq!(first_recovery(&mut events).await?, image);
    assert_cancel_ends_the_wait(fixture, waiting, invocation).await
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

/// Crashes the agent at an image in `read`, which reads the items 0 to 3 and sends a request for
/// each. Checks that it continues from the image and has each item once.
async fn assert_items_continue_from_an_image(
    fixture: InFlightFixture,
    read: JoinHandle<anyhow::Result<AgentResult>>,
    items: usize,
    at_end: bool,
) -> anyhow::Result<()> {
    fixture.image_in_item_read(items, at_end).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let result = read.await??.into_typed::<String>()?;
    assert_eq!(
        result,
        format!(
            "{} [item-0#1];[item-1#1];[item-2#1];[item-3#1]",
            heap_checksum(1)
        )
    );
    fixture.assert_requested_once(&["item-0", "item-1", "item-2", "item-3"]);
    let restored = first_recovery(&mut events).await?;
    let oplog = fixture.oplog().await?;
    assert!(
        is_image_in_item_read(&oplog, position_of(&oplog, restored), items, at_end),
        "the start after the crash used the image at {restored}, taken in the read"
    );
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// The invocation waits for the next item of its input when the image is taken.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_waiting_read_of_a_stream_input_continues_from_an_image_after_a_crash(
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
    let read = fixture.spawn_send_items(4, 1000);
    assert_items_continue_from_an_image(fixture, read, 2, false).await
}

/// The guest read the end of its input, and still holds the future of its outcome.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_unread_stream_outcome_continues_from_an_image_after_a_crash(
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
    let read = fixture.spawn_send_items(4, 1000);
    assert_items_continue_from_an_image(fixture, read, 4, true).await
}

/// The invocation waits for the next item of the stream that another agent returned.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_waiting_read_of_a_returned_stream_continues_from_an_image_after_a_crash(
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
    let read = fixture.spawn("read_items_of", data_value!("target", 4u32, 1000u64));
    assert_items_continue_from_an_image(fixture, read, 2, false).await
}

/// The agent suspends while it waits for each item, after it wrote an image, and each start
/// continues from that image.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_suspended_stream_read_continues_from_the_image_of_its_suspension(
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
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    let result = fixture
        .spawn_send_items(2, 4000)
        .await??
        .into_typed::<String>()?;
    assert_eq!(
        result,
        format!("{} [item-0#1];[item-1#1]", heap_checksum(1))
    );
    fixture.assert_requested_once(&["item-0", "item-1"]);
    let recoveries = recoveries(&mut events);
    let oplog = fixture.oplog().await?;
    let mut read = recoveries
        .iter()
        .filter(|(_, error)| error.is_none())
        .map(|(image, _)| consumed(&oplog[..position_of(&oplog, *image)]).items)
        .collect::<Vec<_>>();
    read.dedup();
    assert_eq!(
        read,
        [0, 1, 2],
        "each wait, for an item or for the timer after them, continued from its own image: \
         {recoveries:?}"
    );
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// The invocation reads two more items after its only image. The start from that image gives it
/// those items again from the oplog, with the requests between them, and then the last one.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn items_read_after_the_image_come_from_the_oplog(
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
        one_image_before_the_timers,
    )
    .await?;
    let read = fixture.spawn_send_items(8, 800);
    let image = fixture.image_in_item_read(1, false).await?;
    fixture
        .executor
        .wait_for_oplog(
            &fixture.worker_id,
            IMAGE_TIMEOUT,
            "two items after the image",
            |oplog| {
                let after = oplog
                    .iter()
                    .position(|entry| entry.oplog_index > image)
                    .unwrap_or(oplog.len());
                consumed(&oplog[after..]).items >= 2
            },
        )
        .await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let result = read.await??.into_typed::<String>()?;
    let items = (0..8)
        .map(|item| format!("item-{item}"))
        .collect::<Vec<_>>();
    let answers = items
        .iter()
        .map(|item| format!("[{item}#1]"))
        .collect::<Vec<_>>()
        .join(";");
    assert_eq!(result, format!("{} {answers}", heap_checksum(1)));
    fixture.assert_requested_once(&items.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(first_recovery(&mut events).await?, image);
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// Drops the entries of the suspended agent from `first` on, as a revert does, with the marker that a
/// history with streams needs after it. Then writes a copy of the record of `image`, which is among
/// the dropped entries. The copy is sound, but it does not fit the history.
/// Then restarts the executor and gives the recoveries of the agent and the one result of
/// `finished`, together with the index of the copy.
async fn restart_with_image_of_dropped_entries(
    fixture: InFlightFixture,
    first: OplogIndex,
    image: OplogIndex,
) -> anyhow::Result<(OplogIndex, Vec<(OplogIndex, Option<String>)>, String)> {
    let agent = &fixture.worker_id.agent_id;
    let stored = fixture.executor.stored_oplog(agent).await;
    let end = OplogIndex::from_u64(stored.len() as u64);
    assert!(first <= image && image <= end);
    let dropped = OplogRegion { start: first, end };
    let marker = StreamSessionRecord::ForkCut(StreamForkCutRecord {
        format_version: DURABLE_STREAM_FORMAT_VERSION,
        request_hash: vec![0; 32],
        creation_fingerprint: fixture.executor.agent_fingerprint(agent).await?,
        export: None,
        cut_index: first.previous(),
        revert: Some(dropped.clone()),
        // Above every epoch that the dropped entries issued.
        epoch_floor: 1000,
        selected_stream_id: None,
        retained_through: None,
    });
    let revert = OplogEntry::revert(
        dropped,
        fixture.component.revision,
        Box::new(Caller::anonymous()),
    );
    let copy = stored[image.as_u64() as usize - 1].clone();
    fixture
        .executor
        .add_and_commit_oplog_entry(agent, revert)
        .await?;
    let summary = DurableStreamEventSummary::session(&marker);
    fixture
        .executor
        .add_and_commit_oplog_entry(
            agent,
            OplogEntry::stream_session(None, OplogPayload::Inline(Box::new(marker)), summary),
        )
        .await?;
    let copy = fixture
        .executor
        .add_and_commit_oplog_entry(agent, copy)
        .await?;
    assert_eq!(
        copy,
        end.next().next().next(),
        "the agent added nothing in between"
    );

    let InFlightFixture {
        executor,
        settings,
        component,
        agent_id,
        worker_id,
        requests: _requests,
        image_storage: _image_storage,
        _peer,
    } = fixture;
    let executor = executor
        .restart_with(Teardown::Release, settings.overrides())
        .await?;
    let mut events = executor.capture_output(&worker_id).await?;
    let finished = executor
        .invoke_and_await_typed::<Vec<String>>(&component, &agent_id, "finished", data_value!())
        .await?;
    let [result] = &finished[..] else {
        panic!("one finished run: {finished:?}")
    };
    Ok((copy, recoveries(&mut events), result.clone()))
}

/// An image says that the guest read two items, but the history has only the first. The start rejects
/// the image and continues from the one before it.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_image_with_more_items_than_the_journal_falls_back_to_the_image_before_it(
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
    let read = fixture.spawn("read_items_of", data_value!("target", 3u32, 8000u64));
    let before = fixture.image_in_item_read(1, false).await?;
    let image = fixture.image_in_item_read(2, false).await?;
    fixture
        .executor
        .wait_for_status(&fixture.worker_id, AgentStatus::Suspended, IMAGE_TIMEOUT)
        .await?;
    let second = item_indexes(&fixture.oplog().await?)[1];
    assert!(before < second);
    read.abort();

    let (copy, recoveries, result) =
        restart_with_image_of_dropped_entries(fixture, second, image).await?;
    assert_eq!(
        result,
        format!("{} [item-0#1];[item-1#2];[item-2#1]", heap_checksum(1)),
        "the guest read the dropped item again"
    );
    assert!(
        matches!(
            &recoveries[..],
            [(rejected, Some(error)), (restored, None), ..]
                if *rejected == copy
                    && error.contains("the journal of the stream ends at 1")
                    && *restored == before
        ),
        "the start rejects the copy at {copy} and restores the image at {before}: {recoveries:?}"
    );
    Ok(())
}

/// An image waits for the outcome of a stream of a call that the history does not have. No other image
/// is left, so the start replays the history, and the invocation makes the call again. The target
/// finished the stream of the dropped call: replay of an unfinished one waits for its reader.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_image_of_a_stream_without_a_session_falls_back_to_a_full_replay(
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
    let read = fixture.spawn("read_items_of", data_value!("target", 1u32, 8000u64));
    let image = fixture.image_in_item_read(1, true).await?;
    fixture
        .executor
        .wait_for_status(&fixture.worker_id, AgentStatus::Suspended, IMAGE_TIMEOUT)
        .await?;
    let oplog = fixture.oplog().await?;
    let started = oplog
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .expect("the invocation started");
    read.abort();

    let (copy, recoveries, result) =
        restart_with_image_of_dropped_entries(fixture, started.next(), image).await?;
    assert_eq!(
        result,
        format!("{} [item-0#2]", heap_checksum(1)),
        "the guest read the stream from its start"
    );
    assert!(
        matches!(&recoveries[..], [(rejected, Some(error)), ..]
            if *rejected == copy && error.contains("the session has no stream")),
        "the start rejects the copy at {copy}: {recoveries:?}"
    );
    assert!(
        recoveries[1..].iter().all(|(index, _)| *index > copy),
        "the start after it uses no image: {recoveries:?}"
    );
    Ok(())
}

/// The storage fails once, as `fail_once` arranges for the agent and the entry of the item that it
/// read, while a start opens the stream of an image again. Checks that this start does not use the
/// image for `reason`, that the record stays valid, and that the call is not made again.
async fn assert_storage_failure_skips_the_image(
    fixture: InFlightFixture,
    fail_once: impl FnOnce(&InFlightFixture, OplogIndex),
    reason: &str,
) -> anyhow::Result<()> {
    let agent = &fixture.worker_id.agent_id;
    let target = fixture
        .executor
        .start_agent(
            &fixture.component.id,
            agent_key!("OverlappingWalkers", "target"),
        )
        .await?;
    let read = fixture.spawn("read_items_of", data_value!("target", 2u32, 8000u64));
    let image = fixture.image_in_item_read(1, false).await?;
    fixture
        .executor
        .wait_for_status(&fixture.worker_id, AgentStatus::Suspended, IMAGE_TIMEOUT)
        .await?;
    fail_once(&fixture, item_indexes(&fixture.oplog().await?)[0]);
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.resume(&fixture.worker_id, false).await?;

    let result = read.await??.into_typed::<String>()?;
    assert_eq!(
        result,
        format!("{} [item-0#1];[item-1#1]", heap_checksum(1))
    );
    fixture.assert_requested_once(&["item-0", "item-1"]);
    let recoveries = recoveries(&mut events);
    assert!(
        recoveries.iter().any(|(record, error)| *record == image
            && error.as_ref().is_some_and(|error| error
                .contains("a durable stream of the image does not open")
                && error.contains(reason))),
        "the start with the failure skips the image at {image}: {recoveries:?}"
    );
    assert!(
        !fixture
            .executor
            .rejected_automatic_snapshots(agent)
            .await?
            .contains(&image),
        "a later start can use the image"
    );
    let target = fixture.executor.stored_oplog(&target.agent_id).await;
    assert_eq!(
        target
            .iter()
            .filter(|entry| matches!(entry, OplogEntry::AgentInvocationStarted { .. }))
            .count(),
        2,
        "the target ran its constructor and one invocation"
    );
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_stream_journal_that_does_not_read_once_skips_the_image_and_does_not_reject_it(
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
    let fail_once = |fixture: &InFlightFixture, item| {
        fixture
            .executor
            .fail_next_oplog_read(&fixture.worker_id.agent_id, item)
    };
    assert_storage_failure_skips_the_image(fixture, fail_once, "injected read failure").await
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_stream_index_that_is_not_written_once_skips_the_image_and_does_not_reject_it(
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
    let fail_once = |fixture: &InFlightFixture, _| {
        fixture.settings.index_faults.fail_session_index_writes(
            &fixture.worker_id,
            "advance",
            1,
            KeyValueStorageError::Transient("the index write timed out".into()),
        )
    };
    assert_storage_failure_skips_the_image(fixture, fail_once, "the index write timed out").await
}

/// The first request to prepare or activate the attachment of a stream of `source` that `consumer`
/// reads finds the source temporarily unavailable.
struct UnavailableSource {
    source: OwnedAgentId,
    consumer: OwnedAgentId,
    refused: AtomicBool,
}

#[async_trait]
impl RpcDecorator for UnavailableSource {
    async fn control_durable_stream_attachment(
        &self,
        inner: &dyn Rpc,
        request: StreamAttachmentControlRequest,
        auth_ctx: &AuthCtx,
    ) -> Result<bool, DurableStreamRemoteError<RpcError>> {
        let attaches = matches!(
            &request.operation,
            StreamAttachmentControlOperation::Prepare { key, .. }
            | StreamAttachmentControlOperation::Activate { key, .. }
                if key.producer == self.source.agent_id && key.consumer == self.consumer.agent_id
        );
        if attaches && !self.refused.swap(true, Ordering::SeqCst) {
            return Err(DurableStreamRemoteError::Unavailable);
        }
        inner
            .control_durable_stream_attachment(request, auth_ctx)
            .await
    }
}

/// The executor restarts while the invocation reads a stream of another agent, which is unavailable
/// at first. The start opens the stream of the image again, for which it needs that agent. It waits
/// for the agent and uses the image.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_start_from_an_image_waits_for_the_unavailable_source_of_a_stream(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    let source = fixture
        .executor
        .start_agent(
            &fixture.component.id,
            agent_key!("OverlappingWalkers", "source"),
        )
        .await?;
    let read = fixture.spawn_send_items(3, 2000);
    fixture.image_in_item_read(1, false).await?;
    read.abort();

    let unavailable = Arc::new(UnavailableSource {
        source: source.clone(),
        consumer: fixture.worker_id.clone(),
        refused: AtomicBool::new(false),
    });
    fixture.executor = fixture
        .executor
        .restart_with(
            Teardown::Drop,
            TestExecutorOverrides {
                wrap_rpc: Some(unavailable.clone().wrap_rpc()),
                ..fixture.settings.overrides()
            },
        )
        .await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.resume(&fixture.worker_id, true).await?;

    let restored = first_recovery(&mut events).await?;
    let oplog = fixture.oplog().await?;
    assert!(
        is_image_in_item_read(&oplog, position_of(&oplog, restored), 1, false),
        "the start used the image at {restored}, taken in the read"
    );
    assert!(
        unavailable.refused.load(Ordering::SeqCst),
        "a control of the attachment found the source unavailable"
    );
    fixture
        .executor
        .wait_for_oplog(
            &fixture.worker_id,
            IMAGE_TIMEOUT,
            "the end of the read",
            |oplog| {
                oplog
                    .iter()
                    .filter(|entry| {
                        matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                    })
                    .count()
                    == 2
            },
        )
        .await?;
    let result = format!("{} [item-0#1];[item-1#1];[item-2#1]", heap_checksum(1));
    assert_eq!(fixture.finished().await?, std::slice::from_ref(&result));
    fixture.assert_requested_once(&["item-0", "item-1", "item-2"]);
    let source = fixture.executor.stored_oplog(&source.agent_id).await;
    assert_eq!(
        source
            .iter()
            .filter(|entry| matches!(entry, OplogEntry::AgentInvocationStarted { .. }))
            .count(),
        2,
        "the source ran its constructor and one invocation"
    );
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// Two overlapping invocations wait for the next items of their streams when the image is taken. After
/// the crash both continue, and a full replay has the same order of their items and requests.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn overlapping_stream_reads_continue_from_an_image_after_a_crash(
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
    let slow = fixture.spawn(
        "read_items_of",
        data_value!("slow", "slow-target", 3u32, 1500u64),
    );
    let quick = fixture.spawn(
        "read_items_of",
        data_value!("quick", "quick-target", 4u32, 1100u64),
    );
    let waits = |oplog: &[PublicOplogEntryWithIndex], position: usize| {
        open_entries(&oplog[position])
            .is_some_and(|open| open.invocations.len() == 2 && open.calls.is_empty())
            && items_by_reader(&oplog[..position]).len() == 2
            && consumed(&oplog[..position]).terminals == 0
    };
    fixture
        .executor
        .wait_for_oplog(
            &fixture.worker_id,
            IMAGE_TIMEOUT,
            "an image in the reads of both streams",
            |oplog| (0..oplog.len()).any(|position| waits(oplog, position)),
        )
        .await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    assert_eq!(
        slow.await??.into_typed::<String>()?,
        format!(
            "{} [slow-item-0#1];[slow-item-1#1];[slow-item-2#1]",
            heap_checksum(1)
        )
    );
    assert_eq!(
        quick.await??.into_typed::<String>()?,
        format!(
            "{} [quick-item-0#1];[quick-item-1#1];[quick-item-2#1];[quick-item-3#1]",
            heap_checksum(1)
        )
    );
    fixture.assert_requested_once(&[
        "quick-item-0",
        "quick-item-1",
        "quick-item-2",
        "quick-item-3",
        "slow-item-0",
        "slow-item-1",
        "slow-item-2",
    ]);
    let restored = first_recovery(&mut events).await?;
    let oplog = fixture.oplog().await?;
    assert!(
        waits(&oplog, position_of(&oplog, restored)),
        "the start after the crash used the image at {restored}, in which both reads wait"
    );
    fixture.assert_settled().await?;

    let log = fixture.log().await?;
    assert_eq!(log.len(), 7);
    fixture.image_storage.damaged.store(true, Ordering::SeqCst);
    fixture.executor = fixture.executor.restart(Teardown::Release).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    assert_eq!(
        fixture.log().await?,
        log,
        "a full replay interleaves the reads as the restored agent did"
    );
    let recoveries = recoveries(&mut events);
    assert!(
        !recoveries.is_empty() && recoveries.iter().all(|(_, error)| error.is_some()),
        "the start restored none of the damaged images: {recoveries:?}"
    );
    Ok(())
}

/// The guest dropped the stream of a call after one item and kept the future of its outcome. The start
/// from the image does not record another request to cancel the stream, and the outcome does not
/// come.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn the_outcome_of_a_dropped_stream_does_not_come_after_a_start_from_an_image(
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
    let read = fixture.spawn("drop_items_of", data_value!("target", 4u32, 2000u64));
    let drops = |oplog: &[PublicOplogEntryWithIndex]| {
        session_records(oplog)
            .filter(|(_, record)| matches!(record, StreamSessionRecord::ConsumerCancelIntent(_)))
            .count()
    };
    let waits = |oplog: &[PublicOplogEntryWithIndex], position: usize| {
        open_entries(&oplog[position])
            .is_some_and(|open| open.invocations.len() == 1 && !open.calls.is_empty())
            && drops(&oplog[..position]) == 1
    };
    let oplog = fixture
        .executor
        .wait_for_oplog(
            &fixture.worker_id,
            IMAGE_TIMEOUT,
            "an image after the drop of the stream",
            |oplog| (0..oplog.len()).any(|position| waits(oplog, position)),
        )
        .await?;
    let image = (0..oplog.len())
        .find(|position| waits(&oplog, *position))
        .map(|position| oplog[position].oplog_index)
        .expect("the awaited image");
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let result = read.await??.into_typed::<String>()?;
    assert_eq!(
        result,
        format!("{} [item-0#1] no outcome", heap_checksum(1))
    );
    fixture.assert_requested_once(&["item-0"]);
    // The agent also suspended in the read of the item, before the drop.
    let mut restored = first_recovery(&mut events).await?;
    while restored < image {
        restored = first_recovery(&mut events).await?;
    }
    let oplog = fixture.oplog().await?;
    assert!(
        waits(&oplog, position_of(&oplog, restored)),
        "the start after the crash used the image at {restored}, taken after the drop"
    );
    assert_eq!(
        drops(&oplog),
        1,
        "the agent recorded one request to cancel the stream"
    );
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// The invocation reads two streams of its input and a stream inside a third one when the image is
/// taken. After the crash another inner stream arrives, which gets a number of its own.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn streams_inside_a_stream_continue_from_an_image_after_a_crash(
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
    let read = fixture.executor.spawn_invoke_and_await_with_key(
        &fixture.component,
        &agent_key!("OverlappingWalkers", "source"),
        &IdempotencyKey::fresh(),
        "send_groups",
        data_value!("in-flight", 1500u64),
    );
    // The first group, and one item of it and one of the others.
    let waits = |oplog: &[PublicOplogEntryWithIndex], position: usize| {
        open_entries(&oplog[position])
            .is_some_and(|open| open.invocations.len() == 1 && open.calls.is_empty())
            && items_by_reader(&oplog[..position]) == [1, 1, 1]
            && consumed(&oplog[..position]).terminals == 0
    };
    fixture
        .executor
        .wait_for_oplog(
            &fixture.worker_id,
            IMAGE_TIMEOUT,
            "an image in the reads of the first group and of the others",
            |oplog| (0..oplog.len()).any(|position| waits(oplog, position)),
        )
        .await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let result = read.await??.into_typed::<String>()?;
    assert_eq!(
        result,
        format!(
            "{} [first-item-0#1];[first-item-1#1] \
             [other-item-0#1];[other-item-1#1];[other-item-2#1] \
             [second-item-0#1];[second-item-1#1]",
            heap_checksum(1)
        )
    );
    let restored = first_recovery(&mut events).await?;
    let oplog = fixture.oplog().await?;
    assert!(
        waits(&oplog, position_of(&oplog, restored)),
        "the start after the crash used the image at {restored}, before the second group"
    );
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// The guest cancels each read that waits too long and reads again, before the image and after it. No
/// item is lost or comes twice.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn cancelled_reads_continue_from_an_image_after_a_crash(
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
    let read = fixture.spawn(
        "read_items_with_cancels",
        data_value!("target", 4u32, 1000u64, 300u64),
    );
    // The guest cancelled a read before, and the read of the image waits beside its timer.
    let waits = |oplog: &[PublicOplogEntryWithIndex], position: usize| {
        let before = &oplog[..position];
        open_entries(&oplog[position]).is_some_and(|open| {
            let timers = before
                .iter()
                .filter(|entry| is_timer(entry) && open.calls.contains(&entry.oplog_index));
            open.invocations.len() == 1 && timers.count() == 1
        }) && ended_timers(before) >= 1
            && consumed(before).items >= 2
            && consumed(before).terminals == 0
    };
    fixture
        .executor
        .wait_for_oplog(
            &fixture.worker_id,
            IMAGE_TIMEOUT,
            "an image in a read with a timer",
            |oplog| (0..oplog.len()).any(|position| waits(oplog, position)),
        )
        .await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let result = read.await??.into_typed::<String>()?;
    assert_eq!(
        result,
        format!(
            "{} [item-0#1];[item-1#1];[item-2#1];[item-3#1]",
            heap_checksum(1)
        )
    );
    let restored = first_recovery(&mut events).await?;
    let oplog = fixture.oplog().await?;
    assert!(
        waits(&oplog, position_of(&oplog, restored)),
        "the start after the crash used the image at {restored}, in which a read waits"
    );
    assert!(
        ended_timers(&oplog[position_of(&oplog, restored)..]) >= 1,
        "the guest cancelled a read after the image too"
    );
    fixture.assert_full_replay_gives(&[result]).await?;
    Ok(())
}

/// Checks what `return_then_work` and `return_then_walk` keep: the heap that their background work
/// has since before the image, and the answer to each request, which the peer got once.
fn background_result(tag: &str, steps: u32) -> String {
    let answers = (0..steps)
        .map(|step| format!("[{tag}-{step}#1]"))
        .collect::<Vec<_>>()
        .join(";");
    format!("{} {answers}", heap_checksum(1))
}

/// Crashes the serial agent while the background work of `method`, whose result the caller already
/// has, waits for a timer in an image. Checks that the work goes on from the image, and that the
/// history has one result of the invocation.
async fn assert_background_work_continues_from_an_image(
    fixture: InFlightFixture,
    method: &str,
    is_expected: fn(&anyhow::Result<AgentResult>) -> bool,
) -> anyhow::Result<()> {
    let result = fixture.spawn(method, data_value!(1500u64, 3u32)).await?;
    assert!(is_expected(&result), "{result:?}");
    let image = fixture.image_after_return(1).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let finished = [background_result("background", 3)];
    assert_eq!(fixture.finished().await?, finished);
    fixture.assert_requested_once(&["background-0", "background-1", "background-2"]);
    assert!(
        first_recovery(&mut events).await? >= image,
        "the start after the crash used an image taken after the return"
    );
    let oplog = fixture.oplog().await?;
    let results = oplog[..position_of(&oplog, image)]
        .iter()
        .filter(|entry| is_result(entry))
        .count();
    let settled = position_of(&oplog, image)
        + oplog[position_of(&oplog, image)..]
            .iter()
            .position(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationSettled(_)))
            .expect("the background work ended");
    assert_eq!(
        oplog[..settled]
            .iter()
            .filter(|entry| is_result(entry))
            .count(),
        results,
        "the restored invocation records no second result"
    );
    fixture.assert_full_replay_gives(&finished).await?;
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn background_work_after_a_result_continues_from_an_image_after_a_crash(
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
    assert_background_work_continues_from_an_image(fixture, "return_then_work", Result::is_ok).await
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn background_work_after_a_failure_continues_from_an_image_after_a_crash(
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
    assert_background_work_continues_from_an_image(fixture, "cancel_then_work", Result::is_err)
        .await
}

/// The invocation gave its result in time. A start from an image that reads this result for longer
/// than the limit does not make a timeout of it.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_recorded_result_does_not_time_out_in_a_start_from_an_image(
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
        short_invocations,
    )
    .await?;
    fixture
        .spawn("return_then_work", data_value!(1500u64, 3u32))
        .await??;
    let image = fixture.image_after_return(1).await?;
    let stored = fixture
        .executor
        .stored_oplog(&fixture.worker_id.agent_id)
        .await;
    let result = stored
        .iter()
        .rev()
        .find_map(|entry| match entry {
            OplogEntry::AgentInvocationFinished {
                result: FinishedResult::Payload(OplogPayload::External { payload_id, .. }),
                ..
            } => Some(payload_id.clone()),
            _ => None,
        })
        .expect("the result is in the blob storage");
    *fixture.image_storage.slow.lock().unwrap() = Some(result);
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    assert_eq!(
        fixture.finished().await?,
        [background_result("background", 3)]
    );
    fixture.assert_requested_once(&["background-0", "background-1", "background-2"]);
    assert!(first_recovery(&mut events).await? >= image);
    assert!(
        fixture.image_storage.slow_reads.load(Ordering::SeqCst) > 0,
        "the start read the result from the blob storage"
    );
    let failed = fixture
        .oplog()
        .await?
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
        .count();
    assert_eq!(failed, 0, "no attempt of the invocation failed");
    Ok(())
}

/// The agent suspends in each timer of the background work. Each start continues from the image of
/// the suspension before it.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn suspended_background_work_continues_from_the_image_of_its_suspension(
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
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture
        .spawn("return_then_work", data_value!(4000u64, 2u32))
        .await??;
    let finished = [background_result("background", 2)];
    assert_eq!(fixture.finished().await?, finished);
    fixture.assert_requested_once(&["background-0", "background-1"]);
    let images = images_in_flight(&fixture.oplog().await?);
    assert!(images.len() >= 2, "an image in each timer: {images:?}");
    assert_eq!(
        recoveries(&mut events),
        images
            .into_iter()
            .map(|image| (image, None))
            .collect::<Vec<_>>(),
        "each start restores the image of the suspension before it"
    );
    fixture.assert_full_replay_gives(&finished).await?;
    Ok(())
}

/// An invocation that returned is between two that run: one started before it, and one after its
/// result. All three continue from the image.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_returned_invocation_between_running_ones_continues_from_an_image_after_a_crash(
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
    let first = fixture.spawn("walk", data_value!("first", 20u64, 2500u64, 2u32));
    fixture.image_in_flight(1).await?;
    fixture
        .spawn("return_then_walk", data_value!("returned", 2100u64, 2u32))
        .await??;
    let last = fixture.spawn("walk", data_value!("last", 40u64, 2300u64, 2u32));
    let image = fixture.image_after_return(3).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    assert_walk(first.await??, "first", 20, 2)?;
    assert_walk(last.await??, "last", 40, 2)?;
    fixture.assert_walkers_settled().await?;
    let log = fixture.log().await?;
    let mut sorted = log.clone();
    sorted.sort();
    let mut expected = ["[first-0#1]", "[first-1#1]", "[last-0#1]", "[last-1#1]"]
        .map(str::to_string)
        .to_vec();
    expected.push(background_result("returned", 2));
    expected.sort();
    assert_eq!(sorted, expected);
    assert!(
        first_recovery(&mut events).await? >= image,
        "the start after the crash used an image taken after the return"
    );
    fixture.assert_settled().await?;

    fixture.image_storage.damaged.store(true, Ordering::SeqCst);
    fixture.executor = fixture.executor.restart(Teardown::Release).await?;
    assert_eq!(
        fixture.log().await?,
        log,
        "a full replay interleaves the walks as the restored agent did"
    );
    Ok(())
}

/// The invocation started a request and a timer before it returned. The background work gets both
/// results after the crash.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn calls_from_before_the_return_continue_from_an_image_after_a_crash(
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
    fixture
        .spawn(
            "return_with_open_calls",
            data_value!("slow-answer", 2500u64),
        )
        .await??;
    let after_return = fixture.image_after_return(1).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let finished = [format!("{} <> [after#1]", heap_checksum(1))];
    assert_eq!(fixture.finished().await?, finished);
    let image = first_recovery(&mut events).await?;
    assert!(
        image >= after_return,
        "the start after the crash used an image taken after the return"
    );
    let oplog = fixture.oplog().await?;
    let open = oplog
        .iter()
        .filter(|entry| entry.oplog_index == image)
        .find_map(open_entries)
        .expect("the start after the crash used an image");
    // The background work makes its own call only after it has the results of both.
    let calls = oplog
        .iter()
        .filter(|entry| open.calls.contains(&entry.oplog_index))
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) => Some(start.function_name.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    for function in ["client::send", "wait-for"] {
        assert!(
            calls.iter().any(|name| name.ends_with(function)),
            "the image holds the call of {function}: {calls:?}"
        );
    }
    let fixture = fixture.assert_full_replay_gives(&finished).await?;
    let requests = fixture.requests.lock().unwrap().clone();
    assert_eq!(requests.get("after"), Some(&1));
    assert_eq!(
        requests
            .iter()
            .filter(|(tag, _)| *tag != "after")
            .map(|(_, count)| *count)
            .collect::<Vec<_>>(),
        [2],
        "the peer got the open request again with the same key, and no third time"
    );
    Ok(())
}

/// The caller lends a scope card, which the invocation no longer has after its return. The wallet
/// does not list it either when the background work continues from an image.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_lent_scope_card_stays_cut_off_after_a_start_from_an_image(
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
    let listed = fixture
        .executor
        .invoke_and_await_typed::<u32>(
            &fixture.component,
            &agent_key!("SerialWaiter", "lender"),
            "lend_scope_card",
            data_value!("in-flight", 4000u64),
        )
        .await?;
    assert_eq!(
        listed, 1,
        "the invocation has the lent card before its return"
    );
    let image = fixture.image_after_return(1).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;

    let finished = [format!("{} 0", heap_checksum(1))];
    assert_eq!(fixture.finished().await?, finished);
    assert!(first_recovery(&mut events).await? >= image);
    fixture.assert_full_replay_gives(&finished).await?;
    Ok(())
}
