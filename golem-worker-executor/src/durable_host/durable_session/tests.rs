//! Session and producer tests exercise cancellation records, exact-source terminal inspection,
//! and teardown primitives. Calling `replay_disposal_is_complete` directly does not prove the
//! production `DroppedDurableInput::defer_if_replaying` integration: spawning under resident
//! task ownership, aborting on teardown, and publishing live through `finish_at` before cleanup
//! forwarding are integration contracts. The related worker-executor suite is
//! `tests/tool_streaming/snapshot_attachments.rs`, including
//! `cancelled_stdin_disposal_replay_consumes_historical_finish`,
//! `producer_disposal_receipt_blocks_invocation_success`, and
//! `producer_disposal_receipt_blocks_closed_notification`. Those scenarios do not by themselves
//! establish coverage of every `defer_if_replaying` spawn/abort/admission branch.

use super::input::discards_input_after_terminal;
use super::*;
use crate::durable_host::durability::{ClassifiedHostError, HostFailureKind};
use crate::durable_host::durable_stream::AttachedStreamSegmentSource;
use crate::durable_host::durable_stream::SessionError;
use crate::durable_host::durable_stream::tests::{
    TestIdentity, TestOplog, attachment_key, identity, registration, test_fence,
};
use crate::durable_host::schema_value_stream::ExecutorProjectionStreams;
use crate::durable_host::stream_bus::LiveStreamEventPayload;
use crate::durable_host::stream_transport::{output_stream_pair, test_output_stream_pair};
use crate::grpc::InvocationSessionSender;
use crate::services::oplog::TEST_READ;
use crate::services::oplog::{CommitLevel, DurableStreamOplogRecord};
use crate::services::rpc::{DurableStreamRemoteError, RpcDemand, RpcError};
use crate::worker::target::ResolvedTarget;
use golem_common::base_model::component::ComponentRevision;
use golem_common::base_model::durable_stream::{
    AttachmentId, LocalStreamId, LocalStreamReaderId, MAX_STREAM_VALUE_TRAVERSAL_DEPTH,
    PersistedInvocationTarget, PersistedStreamInvocationDescriptor, ResumeAttemptDescriptor,
    StartAttemptDescriptor, StreamAttachmentActivatedRecord, StreamAttachmentKey, StreamId,
    StreamInvocationId, StreamOffset, StreamRegistrationInvocation, StreamSessionAttachedRecord,
    StreamSessionExpiryPolicy, StreamSessionFinishedRecord, StreamSessionMapping,
    StreamSessionPreparedRecord,
};
use golem_common::base_model::environment::EnvironmentId;
use golem_common::base_model::oplog::OplogEntry;
use golem_common::base_model::{AgentFingerprint, AgentId, IdempotencyKey};
use golem_common::model::InvocationRequestOperation;
use golem_common::model::StoredAgentInvocationPayload;
use golem_common::model::account::AccountId;
use golem_common::model::agent::AgentConfigEntryDto;
use golem_common::model::agent::InvocationFreshnessDisposition;
use golem_common::model::invocation_context::TraceId;
use golem_common::model::oplog::OplogPayload;
use golem_common::model::{OplogIndex, OwnedAgentId};
use golem_schema::proto::golem::schema::{ListValue, SchemaValueStreamReference, schema_value};
use golem_schema::schema::schema_value::UnionValuePayload;
use golem_schema::schema::tool::compatibility::{
    ProjectionNode, ProjectionPlan, ProjectionStreamHandler, RecordFieldProjection,
};
use golem_schema::schema::{
    DiscriminatorRule, FieldDiscriminator, MetadataEnvelope, NamedFieldType, UnionBranch, UnionSpec,
};
use test_r::test;
use uuid::Uuid;
use wasmtime::component::TerminalConsumption;

async fn local_result(
    streams: &StreamSession,
) -> Result<Option<golem_common::model::oplog::ReturnedValue>, SessionError> {
    let Some(index) = streams.current_control_metadata().await?.result_position() else {
        return Ok(None);
    };
    streams
        .producer
        .read_invocation_result_value(index, streams.session_key.idempotency_key)
        .await
        .map(Some)
        .map_err(SessionError::from)
}

fn consumer_cancellation(
    direction: SessionStreamRole,
    details: Option<String>,
) -> StreamCancellationRequest {
    StreamCancellationRequest {
        direction,
        side: StreamEndpointSide::Consumer,
        authored_by: StreamTerminalAuthor::Host,
        terminal: StreamTerminal::ConsumerCancelled { details },
    }
}

fn producer_interruption(direction: SessionStreamRole, details: &str) -> StreamCancellationRequest {
    StreamCancellationRequest {
        direction,
        side: StreamEndpointSide::Producer,
        authored_by: StreamTerminalAuthor::Host,
        terminal: StreamTerminal::Failed(StreamError::Interrupted(details.into())),
    }
}

fn receive_guard_counts() -> (ReceiveGuard, Arc<std::sync::atomic::AtomicUsize>) {
    let live_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let guard = ReceiveGuard {
        _live_call: LiveCallPermit::new(live_calls.clone()),
        interrupt: None,
    };
    (guard, live_calls)
}

fn receive_wait_for_test() -> (
    DurableReadWait,
    Arc<crate::worker::suspension::OwnerSuspension>,
    crate::worker::suspension::SuspensionWait,
) {
    use crate::worker::suspension::OwnerSuspension;
    use crate::worker::suspension::tests::blocked_timer;
    use wasmtime::component::{RuntimeActivityKind, RuntimeObservation, RuntimeObserver};

    let owner = OwnerSuspension::new();
    let (runtime, activity_id, timer) =
        blocked_timer(&owner, Instant::now() + Duration::from_secs(60));
    runtime.observe(RuntimeObservation::ActivityStarted {
        activity: activity_id,
        kind: RuntimeActivityKind::Import,
    });
    let activity = Arc::new(OnceLock::new());
    activity.set(activity_id).unwrap();
    (
        DurableReadWait {
            runtime,
            activity,
            grace: Duration::ZERO,
            recheck: Duration::from_secs(30),
            interrupt: Box::pin(std::future::pending()),
        },
        owner,
        timer,
    )
}

async fn local_binding(
    producer: &DurableStreamStore,
    mapping: &StreamSessionMappingRecord,
) -> StreamBindingRecord {
    producer
        .local_binding(mapping.transport_stream_id, &mapping.handle, mapping.role)
        .await
        .unwrap()
}

async fn persist_mapping(
    producer: &DurableStreamStore,
    session_key: StreamRegistrationInvocation,
    mapping: &StreamSessionMappingRecord,
) -> LocalStreamReaderId {
    let binding = StreamBindingRecord::foreign(mapping);
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key,
                mapping: binding.clone(),
            }),
        )
        .await
        .unwrap();
    let mut metadata = SessionControlMetadata::default();
    producer
        .refresh_control_metadata(&mapping.handle.source_invocation, &mut metadata)
        .await
        .unwrap();
    metadata.reader_id(&binding).unwrap()
}

async fn persist_local_mapping(
    producer: &DurableStreamStore,
    session_key: StreamRegistrationInvocation,
    mapping: &StreamSessionMappingRecord,
) -> StreamBindingRecord {
    let binding = local_binding(producer, mapping).await;
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key,
                mapping: binding.clone(),
            }),
        )
        .await
        .unwrap();
    binding
}

async fn open_local_session(
    producer: Arc<DurableStreamStore>,
    oplog: Arc<dyn Oplog>,
    session_key: StreamRegistrationInvocation,
    mappings: impl IntoIterator<Item = StreamSessionMappingRecord>,
) -> StreamSession {
    let mut bindings = Vec::new();
    for mapping in mappings {
        bindings.push(local_binding(&producer, &mapping).await);
    }
    StreamSession::open(producer, oplog, session_key, bindings)
        .await
        .unwrap()
}

async fn forwarded_input(
    session: &StreamSession,
    handle: DurableStreamHandle,
) -> ForwardedDurableInput {
    let origin = StreamSession::new(
        session.producer.clone(),
        session.oplog.clone(),
        StreamRegistrationInvocation::Local(handle.stream_id.0.into()),
        [],
    );
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 0,
        handle: handle.clone(),
        role: SessionStreamRole::Input,
    };
    origin
        .append_record(
            None,
            StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: origin.session_reference.clone(),
                mapping: StreamBindingRecord::foreign(&mapping),
            }),
        )
        .await
        .unwrap();
    origin.insert_mapping(mapping).unwrap();
    origin
        .endpoint(handle, 0, SessionStreamRole::Input)
        .await
        .unwrap()
        .into_forwarded()
        .unwrap()
}

#[test]
#[test_r::timeout("5s")]
async fn quiet_durable_source_stop_preserves_journal_and_same_key_continuation() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let key = StreamRegistrationInvocation::Local(identity.invocation.idempotency_key);
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 1,
        handle: handle.clone(),
        role: SessionStreamRole::Input,
    };
    let binding = persist_local_mapping(&producer, key.clone(), &mapping).await;
    let streams = StreamSession::open(
        producer.clone(),
        oplog.clone(),
        key.clone(),
        [binding.clone()],
    )
    .await
    .unwrap()
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
    let mut input = DurableInputProducer::new(
        streams
            .endpoint(handle.clone(), 0, SessionStreamRole::Input)
            .await
            .unwrap(),
    );
    let (guard, live_calls) = receive_guard_counts();
    let (stop, signal) = oneshot::channel();
    let kind =
        golem_common::model::InterruptKind::Suspend(golem_common::model::Timestamp::now_utc());
    let (mut suspension, owner, _timer) = receive_wait_for_test();
    suspension.interrupt = Box::pin(async move { signal.await.unwrap() });
    input.pending = Some(input.input.receive(Some(guard), Some(suspension)));
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(
        input
            .pending
            .as_mut()
            .unwrap()
            .as_mut()
            .poll(&mut cx)
            .is_pending()
    );
    assert_eq!(live_calls.load(Ordering::Acquire), 1);
    assert!(crate::worker::suspension::tests::eligible_now(&owner));
    let before = oplog.current_oplog_index().await;
    stop.send(kind).unwrap();
    let read = tokio::time::timeout(Duration::from_millis(100), input.pending.take().unwrap())
        .await
        .expect("quiet durable demand must observe the published stop");
    let error = input.finish_receive(read).unwrap_err();
    assert_eq!(
        error.downcast_ref::<golem_common::model::InterruptKind>(),
        Some(&kind)
    );
    assert_eq!(input.input.consumer_read_ordinal, 0);
    assert_eq!(oplog.current_oplog_index().await, before);
    assert_eq!(live_calls.load(Ordering::Acquire), 0);
    assert!(!crate::worker::suspension::tests::eligible_now(&owner));
    assert!(
        !streams
            .has_journaled_consumer_terminal(&mapping)
            .await
            .unwrap()
    );
    drop(input);

    producer
        .write_items(
            None,
            handle.stream_id,
            0,
            StreamItemsPayload::PackedU8(vec![17, 255]),
        )
        .await
        .unwrap();
    producer
        .end(
            None,
            handle.stream_id,
            2,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();
    let reloaded = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::open(reloaded, oplog.clone(), key, [binding])
        .await
        .unwrap()
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog)));
    let mut resumed = DurableInputProducer::new(
        streams
            .endpoint(handle, 0, SessionStreamRole::Input)
            .await
            .unwrap(),
    );
    assert!(matches!(
        resumed.receive_value(None).await.unwrap(),
        Some(DurableInputEvent::Item(SchemaValue::U8(17), ..))
    ));
    assert!(matches!(
        resumed.receive_value(None).await.unwrap(),
        Some(DurableInputEvent::Item(SchemaValue::U8(255), ..))
    ));
    assert_eq!(resumed.input.consumer_read_ordinal, 2);
    assert!(matches!(
        resumed.receive_value(None).await.unwrap(),
        Some(DurableInputEvent::Terminal {
            terminal: StreamTerminal::Finished,
            ..
        })
    ));
    assert_eq!(resumed.input.consumer_read_ordinal, 3);
}

#[test]
#[test_r::timeout("5s")]
async fn source_selected_item_finishes_consumer_commit_before_later_stop() {
    struct GatedJournal {
        oplog: Arc<TestOplog>,
        entered: tokio::sync::Notify,
        release: tokio::sync::Semaphore,
    }
    #[async_trait::async_trait]
    impl DurableStreamConsumerJournal for GatedJournal {
        async fn commit(&self) -> Result<(), SessionError> {
            self.entered.notify_one();
            self.release.acquire().await.unwrap().forget();
            self.oplog.commit(CommitLevel::Always).await.unwrap();
            Ok(())
        }
        async fn committed_finished_index(
            &self,
            _: &StreamSessionKey,
        ) -> Result<Option<OplogIndex>, SessionError> {
            Ok(None)
        }
    }
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let key = StreamRegistrationInvocation::Local(identity.invocation.idempotency_key);
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 1,
        handle: handle.clone(),
        role: SessionStreamRole::Input,
    };
    let binding = persist_local_mapping(&producer, key.clone(), &mapping).await;
    let journal = Arc::new(GatedJournal {
        oplog: oplog.clone(),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Semaphore::new(0),
    });
    let streams = StreamSession::open(
        producer.clone(),
        oplog.clone(),
        key.clone(),
        [binding.clone()],
    )
    .await
    .unwrap()
    .with_consumer_journal(journal.clone());
    producer
        .write_items(
            None,
            handle.stream_id,
            0,
            StreamItemsPayload::PackedU8(vec![17, 255]),
        )
        .await
        .unwrap();
    let mut input = DurableInputProducer::new(
        streams
            .endpoint(handle.clone(), 0, SessionStreamRole::Input)
            .await
            .unwrap(),
    );
    let (guard, live_calls) = receive_guard_counts();
    let stop = tokio_util::sync::CancellationToken::new();
    let cancelled = stop.clone();
    let kind =
        golem_common::model::InterruptKind::Suspend(golem_common::model::Timestamp::now_utc());
    let (mut suspension, owner, _timer) = receive_wait_for_test();
    suspension.interrupt = Box::pin(async move {
        cancelled.cancelled().await;
        kind
    });
    let mut receive = input.input.receive(Some(guard), Some(suspension));
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    tokio::select! {
        biased;
        _ = journal.entered.notified() => {},
        _ = &mut receive => panic!("receive finished before its withheld journal commit"),
    }
    assert!(!crate::worker::suspension::tests::eligible_now(&owner));
    assert_eq!(live_calls.load(Ordering::Acquire), 1);
    stop.cancel();
    assert!(
        receive.as_mut().poll(&mut cx).is_pending(),
        "later stop must not interrupt selected batch/journal work"
    );
    journal.release.add_permits(1);
    assert!(matches!(
        input.finish_receive(receive.await).unwrap(),
        DurableInputEvent::Item(SchemaValue::U8(17), ..)
    ));
    assert_eq!(live_calls.load(Ordering::Acquire), 0);
    assert_eq!(input.input.consumer_read_ordinal, 1);
    assert!(
        !streams
            .has_journaled_consumer_terminal(&mapping)
            .await
            .unwrap()
    );
    let reader_id = input.input.reader_id.clone().await.unwrap();
    let history = streams.consumer_history(reader_id).await.unwrap();
    assert_eq!(history.events.len(), 2);
    let first_offset = history.events[0].offset;
    assert_eq!(
        history.events[1].offset.sub_index(),
        first_offset.sub_index() + 1
    );
    drop(input);

    let streams = StreamSession::open(producer, oplog.clone(), key, [binding])
        .await
        .unwrap()
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog)));
    let mut resumed = DurableInputProducer::new(
        streams
            .endpoint(handle, 0, SessionStreamRole::Input)
            .await
            .unwrap(),
    );
    let (mut guard, _) = receive_guard_counts();
    guard.interrupt = Some(Box::pin(std::future::ready(kind)));
    let read = resumed.input.receive(Some(guard), None).await.unwrap();
    assert!(read.journaled);
    assert_eq!(read.event.as_ref().unwrap().offset, first_offset);
    assert!(matches!(
        resumed.finish_receive(Ok(read)).unwrap(),
        DurableInputEvent::Item(SchemaValue::U8(17), ..)
    ));
    assert!(matches!(
        resumed.receive_value(None).await.unwrap(),
        Some(DurableInputEvent::Item(SchemaValue::U8(255), ..))
    ));
    assert_eq!(resumed.input.consumer_read_ordinal, 2);
}

#[test]
fn receive_guard_drop_before_poll_releases_live_call() {
    let (guard, live_calls) = receive_guard_counts();
    assert_eq!(live_calls.load(Ordering::Acquire), 1);

    let future = Box::pin(async move {
        let _guard = guard;
        std::future::pending::<()>().await;
    });
    drop(future);

    assert_eq!(live_calls.load(Ordering::Acquire), 0);
}

#[test]
fn receive_guard_covers_post_receive_work() {
    let (guard, live_calls) = receive_guard_counts();
    let (_commit, commit_wait) = tokio::sync::oneshot::channel::<()>();
    let mut future = Box::pin(async move {
        let _guard = guard;
        commit_wait.await.map_err(|error| error.to_string())?;
        Ok::<(), String>(())
    });

    let mut context = Context::from_waker(futures::task::noop_waker_ref());
    assert!(future.as_mut().poll(&mut context).is_pending());
    assert_eq!(live_calls.load(Ordering::Acquire), 1);

    drop(future);
    assert_eq!(live_calls.load(Ordering::Acquire), 0);

    let (guard, live_calls) = receive_guard_counts();
    let mut failed = std::pin::pin!(async move {
        let _guard = guard;
        Err::<(), _>("journal commit failed")
    });
    assert!(failed.as_mut().poll(&mut context).is_ready());
    assert_eq!(live_calls.load(Ordering::Acquire), 0);
}

#[test]
fn replay_receive_guard_has_live_call() {
    let (guard, live_calls) = receive_guard_counts();
    assert_eq!(live_calls.load(Ordering::Acquire), 1);
    drop(guard);
    assert_eq!(live_calls.load(Ordering::Acquire), 0);
}

async fn recorded_input_observation() -> (
    PrepareInputObservation,
    oneshot::Receiver<Result<StreamReadObserver, WorkerExecutorError>>,
) {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let record = StreamSessionRecord::ConsumerItemValue(StreamConsumerItemValueRecord {
        reobserves: None,
        format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
        observation: StreamConsumerObservation::Guest {
            parent_start_index: None,
            invocation: None,
        },
        session_key: StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        reader_id: LocalStreamReaderId {
            introducing_oplog_index: OplogIndex::INITIAL,
            binding_slot: 0,
        },
        source_offset: StreamOffset::new(OplogIndex::from_u64(10), 0),
        consumer_read_ordinal: 0,
        value: vec![42],
        packed_u8: true,
        recursive_mappings: vec![],
    });
    for _ in 0..2 {
        oplog
            .add(OplogEntry::RemoveRetryPolicy {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                invocation_id: None,
                name: "test-policy".to_string(),
            })
            .await
            .unwrap();
    }
    let summary = golem_common::model::oplog::DurableStreamEventSummary::session(&record);
    oplog
        .add(OplogEntry::stream_session(
            None,
            OplogPayload::Inline(Box::new(record.clone())),
            summary,
            None,
        ))
        .await
        .unwrap();
    oplog
        .add(OplogEntry::RemoveRetryPolicy {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            name: "test-policy".to_string(),
            invocation_id: None,
        })
        .await
        .unwrap();
    let replay = ReplayState::new_for_owner(
        None,
        OwnedAgentId {
            environment_id: identity.environment_id,
            agent_id: identity.agent_id,
        },
        oplog.clone(),
        golem_common::model::regions::DeletedRegions::default(),
        None,
        crate::durable_host::tool::operation::OwnerToolOperations::new(),
        oplog.current_oplog_index().await,
        None,
        false,
        crate::durable_host::replay_state::ReplayOverlap::SERIAL,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer,
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    let (result, receiver) = oneshot::channel();
    let (cleanup_sink, _) = mpsc::unbounded_channel();
    (
        PrepareInputObservation {
            observation: PendingConsumerObservation {
                record: record.clone(),
                recorded: Some(ConsumerObservations {
                    original_index: OplogIndex::from_u64(3),
                    original: Arc::new(record),
                    boundaries: vec![(
                        OplogIndex::from_u64(3),
                        StreamConsumerObservation::Guest {
                            parent_start_index: None,
                            invocation: None,
                        },
                    )],
                }),
                introduced: None,
            },
            recorded_delivery: RecordedDelivery::default(),
            streams,
            replay,
            guest_order: None,
            runtime: None,
            activity: crate::durable_host::tail_work::TailWorkTracker::new().activity(),
            incomplete_body: None,
            result,
            runtime_teardown: Arc::new(|| false),
            cleanup_sink,
            trap_context: DurableCallTrapContext {
                retry_from: OplogIndex::INITIAL,
            },
            live_call_permit: LiveCallPermit::new(Arc::new(std::sync::atomic::AtomicUsize::new(0))),
        },
        receiver,
    )
}

#[test]
#[test_r::timeout("10s")]
async fn cancelled_stream_read_reports_divergence_before_and_after_preparation() {
    for prepared in [false, true] {
        let (task, receiver) = recorded_input_observation().await;
        let replay = task.replay.clone();
        let error = if prepared {
            replay.get_oplog_entry(None).await.unwrap();
            drop(task.prepare().await.unwrap());
            let observer = receiver.await.unwrap().unwrap();
            observer(TerminalConsumption::NotDelivered).unwrap_err()
        } else {
            drop(receiver);
            task.prepare()
                .await
                .unwrap_err()
                .downcast::<WorkerExecutorError>()
                .unwrap()
        };
        assert!(matches!(
            error,
            WorkerExecutorError::UnexpectedOplogEntry { .. }
        ));
        assert!(error.to_string().contains("cancelled native stream read"));
        assert!(replay.get_oplog_entry(None).await.is_err());
    }
}

#[test]
#[test_r::timeout("10s")]
async fn replayed_consumer_observation_rejects_changed_input() {
    let (mut task, _receiver) = recorded_input_observation().await;
    let StreamSessionRecord::ConsumerItemValue(record) = &mut task.observation.record else {
        panic!("expected a consumer byte observation");
    };
    record.value[0] = 43;

    let error = task
        .prepare()
        .await
        .unwrap_err()
        .downcast::<WorkerExecutorError>()
        .unwrap();

    assert!(matches!(
        &error,
        WorkerExecutorError::UnexpectedOplogEntry { divergence }
            if divergence.oplog_index == OplogIndex::from_u64(3)
    ));
    assert!(
        error
            .to_string()
            .contains("read differs from original observation")
    );
}

#[test]
#[test_r::timeout("10s")]
async fn cached_consumer_observation_below_retained_start_is_expired() {
    use crate::services::oplog::UnreadableOplog;
    use crate::services::oplog::retention::test_oplog::{at, expired, retained_handle};

    let (mut task, _receiver) = recorded_input_observation().await;
    let agent_id = *task.streams.producer.agent_id();
    task.streams.oplog = retained_handle(task.streams.oplog.clone(), agent_id, at(4));

    let error = task
        .prepare()
        .await
        .unwrap_err()
        .downcast::<SessionError>()
        .unwrap();

    assert_eq!(
        error,
        SessionError::Unreadable(UnreadableOplog::new(&agent_id, expired(4)))
    );
}

#[test]
#[test_r::timeout("10s")]
async fn durable_read_wait_late_binding_preserves_source_and_revokes_on_ready_or_drop() {
    use crate::worker::suspension::OwnerSuspension;
    use crate::worker::suspension::tests::{blocked_timer, eligible_now};
    use wasmtime::component::{RuntimeActivityKind, RuntimeObservation, RuntimeObserver};

    for complete in [false, true] {
        let owner = OwnerSuspension::new();
        let (runtime, activity_id, _timer) =
            blocked_timer(&owner, Instant::now() + Duration::from_secs(60));
        runtime.observe(RuntimeObservation::ActivityStarted {
            activity: activity_id,
            kind: RuntimeActivityKind::Import,
        });
        let activity = Arc::new(OnceLock::new());
        let wait = DurableReadWait {
            runtime,
            activity: activity.clone(),
            grace: Duration::ZERO,
            recheck: Duration::from_secs(30),
            interrupt: Box::pin(std::future::pending()),
        };
        let (tx, rx) = oneshot::channel();
        let starts = Arc::new(AtomicU64::new(0));
        let source_starts = starts.clone();
        let mut future = Box::pin(wait.wait(SourceWaitWake::Recheck, async move {
            source_starts.fetch_add(1, Ordering::Relaxed);
            rx.await.unwrap()
        }));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(future.as_mut().poll(&mut cx).is_pending());
        assert!(!eligible_now(&owner));
        activity.set(activity_id).unwrap();
        assert!(future.as_mut().poll(&mut cx).is_pending());
        assert!(eligible_now(&owner));
        assert_eq!(starts.load(Ordering::Relaxed), 1);
        if complete {
            tx.send(37).unwrap();
            assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(37))));
            // The caller has not journaled or delivered this result yet.
            assert!(!eligible_now(&owner));
        } else {
            drop(future);
            assert!(!eligible_now(&owner));
            assert!(tx.send(37).is_err());
        }
        assert_eq!(starts.load(Ordering::Relaxed), 1);
    }
}

#[test]
#[test_r::timeout("10s")]
async fn durable_read_wait_explicit_interrupt_wins_committed_suspension() {
    use crate::worker::suspension::OwnerSuspension;
    use crate::worker::suspension::tests::{blocked_timer, commit_now};
    use wasmtime::component::{RuntimeActivityKind, RuntimeObservation, RuntimeObserver};

    let owner = OwnerSuspension::new();
    let (runtime, activity_id, _timer) =
        blocked_timer(&owner, Instant::now() + Duration::from_secs(60));
    runtime.observe(RuntimeObservation::ActivityStarted {
        activity: activity_id,
        kind: RuntimeActivityKind::Import,
    });
    let activity = Arc::new(OnceLock::new());
    activity.set(activity_id).unwrap();
    let (tx, rx) = oneshot::channel();
    let wait = DurableReadWait {
        runtime,
        activity,
        grace: Duration::ZERO,
        recheck: Duration::from_secs(30),
        interrupt: Box::pin(async move { rx.await.unwrap() }),
    };
    let mut future =
        std::pin::pin!(wait.wait(SourceWaitWake::Recheck, std::future::pending::<()>()));
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(future.as_mut().poll(&mut cx).is_pending());
    assert!(commit_now(&owner));
    tx.send(InterruptKind::Interrupt(Timestamp::now_utc()))
        .unwrap();
    let Poll::Ready(Err(kind)) = future.as_mut().poll(&mut cx) else {
        panic!("both signals are ready, so explicit interruption must win");
    };
    assert!(matches!(kind, InterruptKind::Interrupt(_)));
    let error = DurableReceiveError::from(kind);
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let session_key = StreamRegistrationInvocation::Local(identity.invocation.idempotency_key);
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 0,
        handle: handle.clone(),
        role: SessionStreamRole::Input,
    };
    let binding = persist_local_mapping(&producer, session_key.clone(), &mapping).await;
    let session = StreamSession::open(producer.clone(), oplog.clone(), session_key, [binding])
        .await
        .unwrap();
    let endpoint = session
        .endpoint(handle.clone(), 0, SessionStreamRole::Input)
        .await
        .unwrap();
    let mut consumer = DurableInputProducer::new(endpoint);
    let before = oplog.current_oplog_index().await;
    let trap = consumer.finish_receive(Err(error)).unwrap_err();
    assert!(matches!(
        trap.downcast_ref::<InterruptKind>(),
        Some(InterruptKind::Interrupt(_))
    ));
    assert!(!consumer.finished);
    assert!(!consumer.dropping);
    assert!(!consumer.input.source_terminal);
    assert!(consumer.pending.is_none());
    assert_eq!(oplog.current_oplog_index().await, before);
    let head = producer.stream_head(&handle).await.unwrap();
    assert!(!head.closed && !head.cancelled);
}

#[test]
async fn fork_consumer_payloads_preserve_observations_under_new_identities() {
    assert_fork_consumer_payloads(false).await;
    assert_fork_consumer_payloads(true).await;
}

async fn assert_local_source_wait_provenance(
    source_kind: StreamSourceKind,
    expected: SourceWaitWake,
) {
    use crate::worker::suspension::OwnerSuspension;
    use crate::worker::suspension::tests::{blocked_timer, eligible_now, resume_deadline_now};
    use wasmtime::component::{RuntimeActivityKind, RuntimeObservation, RuntimeObserver};

    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let root = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: if source_kind == StreamSourceKind::InvocationOutput {
                        StreamRootKind::MethodResult
                    } else {
                        StreamRootKind::MethodInput
                    },
                    recursive_value_path: Vec::new(),
                },
                source_kind,
            ),
        )
        .await
        .unwrap()
        .value;
    let mut handles = vec![root];
    let mut offsets = Vec::new();
    for _ in 0..2 {
        let parent = handles.last().unwrap();
        let written = producer
            .write_items_with_nested(
                None,
                parent.stream_id,
                0,
                StreamItemsPayload::Values(vec![
                    ProtoSchemaValue {
                        value: Some(schema_value::Value::StreamReference(
                            SchemaValueStreamReference { stream_id: 0 },
                        )),
                    }
                    .encode_to_vec(),
                ]),
                vec![registration(
                    &identity,
                    StreamRegistrationCoordinate::Nested {
                        parent_stream_id: parent.stream_id,
                        parent_producer_sequence: 0,
                        recursive_value_path: Vec::new(),
                    },
                    StreamSourceKind::Nested,
                )],
            )
            .await
            .unwrap();
        offsets.push(Some(written.value[0]));
        handles.push(producer.nested_handles(parent.stream_id, 0).await.unwrap()[0].clone());
    }
    offsets.push(None);

    for reconstructed in [false, true] {
        let producer = if reconstructed {
            DurableStreamStore::load(
                oplog.clone(),
                identity.environment_id,
                identity.agent_id,
                identity.fingerprint,
                None,
            )
            .await
            .unwrap()
        } else {
            producer.clone()
        };
        // A forwarded original handle is foreign in the consumer journal even when
        // its producer is this owner. Its registration still determines the wait.
        for forwarded in [false, true] {
            for (index, (handle, after)) in handles.iter().zip(&offsets).enumerate() {
                let mapping = StreamSessionMappingRecord {
                    transport_stream_id: index as u64,
                    handle: handle.clone(),
                    role: SessionStreamRole::Input,
                };
                let key = StreamRegistrationInvocation::Local(
                    uuid::Uuid::from_u128(
                        1000 + index as u128
                            + 100 * u128::from(forwarded)
                            + 200 * u128::from(reconstructed),
                    )
                    .into(),
                );
                let binding = if forwarded {
                    StreamBindingRecord::foreign(&mapping)
                } else {
                    local_binding(&producer, &mapping).await
                };
                let session = StreamSession::open(
                    producer.clone(),
                    oplog.clone(),
                    key.clone(),
                    [binding.clone()],
                )
                .await
                .unwrap();
                session
                    .append_record(
                        None,
                        StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                            format_version: DURABLE_STREAM_FORMAT_VERSION,
                            session_key: key,
                            mapping: binding,
                        }),
                    )
                    .await
                    .unwrap();
                let reader = session.stream_reader(mapping, *after).await.unwrap();
                assert_eq!(reader.source_wait_wake(), expected);
                let mut endpoint = session
                    .endpoint(handle.clone(), index as u64, SessionStreamRole::Input)
                    .await
                    .unwrap();
                endpoint.reader = Some(reader);
                let owner = OwnerSuspension::new();
                let (runtime, activity_id, _timer) =
                    blocked_timer(&owner, Instant::now() + Duration::from_secs(60));
                runtime.observe(RuntimeObservation::ActivityStarted {
                    activity: activity_id,
                    kind: RuntimeActivityKind::Import,
                });
                let activity = Arc::new(OnceLock::new());
                activity.set(activity_id).unwrap();
                let wait = DurableReadWait {
                    runtime,
                    activity,
                    grace: Duration::ZERO,
                    recheck: Duration::from_secs(30),
                    interrupt: Box::pin(std::future::pending()),
                };
                let started = Instant::now();
                let mut receive = endpoint.receive(None, Some(wait));
                assert!(futures::poll!(&mut receive).is_pending());
                // The blocked timer resumes the owner after 60 s; a recheck resumes it sooner.
                let resume = resume_deadline_now(&owner).unwrap_or_else(|| {
                    panic!("depth {index}, reconstructed={reconstructed}, forwarded={forwarded}")
                });
                assert_eq!(
                    resume >= started + Duration::from_secs(59),
                    expected == SourceWaitWake::OnInput,
                    "depth {index}, reconstructed={reconstructed}, forwarded={forwarded}"
                );
                drop(receive);
                assert!(!eligible_now(&owner));
            }
        }
    }
}

#[test]
#[test_r::timeout("10s")]
async fn external_inline_local_readers_and_nested_descendants_suspend_until_input() {
    assert_local_source_wait_provenance(
        StreamSourceKind::ExternalInlineInput,
        SourceWaitWake::OnInput,
    )
    .await;
}

#[test]
#[test_r::timeout("10s")]
async fn agent_hosted_local_readers_and_nested_descendants_can_suspend() {
    assert_local_source_wait_provenance(
        StreamSourceKind::AgentHostedInput,
        SourceWaitWake::Recheck,
    )
    .await;
}

#[test]
#[test_r::timeout("10s")]
async fn invocation_output_local_readers_and_nested_descendants_can_suspend() {
    assert_local_source_wait_provenance(
        StreamSourceKind::InvocationOutput,
        SourceWaitWake::Recheck,
    )
    .await;
}

async fn assert_fork_consumer_payloads(overlay_before_fork: bool) {
    use golem_common::model::durable_stream::StreamForkCutRecord;
    let identity = identity();
    let source_session = identity.invocation.clone();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let preparation = crate::services::worker_fork::lineage::tests::prepared(&identity.invocation);
    let original_attempt = preparation.attempt.attempt_id;
    producer
        .append_session_record(None, StreamSessionRecord::Prepared(preparation))
        .await
        .unwrap();
    let original = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: vec![],
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let offset = StreamOffset::new(OplogIndex::from_u64(90), 3);
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 19,
        handle: original.clone(),
        role: SessionStreamRole::Output,
    };
    let local_source = local_binding(&producer, &mapping).await.source;
    let local_mapping = StreamBindingRecord::foreign(&mapping);
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: StreamRegistrationInvocation::Local(
                    identity.invocation.idempotency_key,
                ),
                mapping: local_mapping.clone(),
            }),
        )
        .await
        .unwrap();
    let reader_id = LocalStreamReaderId {
        introducing_oplog_index: oplog.current_oplog_index().await,
        binding_slot: 0,
    };
    let value = ProtoSchemaValue {
        value: Some(schema_value::Value::StreamReference(
            SchemaValueStreamReference { stream_id: 0 },
        )),
    }
    .encode_to_vec();
    let consumer = StreamConsumerItemValueRecord {
        reobserves: None,
        format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
        observation: StreamConsumerObservation::Host,
        session_key: StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        reader_id,
        source_offset: offset,
        consumer_read_ordinal: 0,
        value: value.clone(),
        packed_u8: false,
        recursive_mappings: vec![StreamBindingRecord::foreign(&mapping)],
    };
    let result = golem_common::model::oplog::ReturnedValue {
        value,
        stream_bindings: vec![StreamBindingRecord::foreign(&mapping)],
    };
    producer
        .append_session_record(
            None,
            StreamSessionRecord::ConsumerItemValue(consumer.clone()),
        )
        .await
        .unwrap();
    oplog
        .add(OplogEntry::agent_invocation_returned(
            identity.invocation.idempotency_key,
            OplogPayload::Inline(Box::new(result.clone())),
            None,
            ComponentRevision::INITIAL,
        ))
        .await
        .unwrap();
    let result_index = oplog.current_oplog_index().await;
    let unavailable = StreamOffset::new(OplogIndex::from_u64(90), 4);
    if overlay_before_fork {
        let streams = StreamSession::new(
            producer.clone(),
            oplog.clone(),
            StreamRegistrationInvocation::Local(source_session.idempotency_key),
            [],
        );
        let attachment = streams.attachment_key(&original, 7).unwrap();
        assert!(
            !producer
                .commit_source_unavailable_overlay(None, attachment, reader_id, unavailable, 1)
                .await
                .unwrap()
        );
    }
    let mut target = identity.invocation.clone();
    target.callee = crate::test_agent_id("fork");
    target.callee_fingerprint = AgentFingerprint(Uuid::from_u128(999));
    let cut = StreamForkCutRecord {
        format_version: DURABLE_STREAM_FORMAT_VERSION,
        request_hash: vec![0; 32],
        creation_fingerprint: target.callee_fingerprint,
        export: None,
        cut_index: oplog.current_oplog_index().await,
        revert: None,
        epoch_floor: 1,
        selected_stream_id: match &local_source {
            StreamRecordReference::Local(id) => Some(*id),
            StreamRecordReference::Foreign(_) => unreachable!(),
        },
        retained_through: None,
    };
    oplog
        .add(OplogEntry::StreamSession {
            timestamp: golem_common::model::Timestamp::now_utc(),
            entity_parent_start_index: None,
            record: OplogPayload::Inline(Box::new(StreamSessionRecord::ForkCut(cut))),
            summary: None,
            tool_contract: None,
        })
        .await
        .unwrap();
    let stale = StreamSession::new(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Remote(target.clone()),
        [],
    );
    assert!(
        stale
            .refresh_control_metadata()
            .await
            .unwrap_err()
            .contains("reconstruction")
    );
    drop(stale);
    let cold = DurableStreamStore::load(
        oplog.clone(),
        target.callee_environment_id,
        target.callee,
        target.callee_fingerprint,
        None,
    )
    .await
    .unwrap();
    let continuation = cold
        .materialize_binding(&local_mapping)
        .await
        .unwrap()
        .handle;
    let retired = StreamSession::new(
        cold.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Remote(source_session.clone()),
        [],
    );
    let metadata = retired.current_control_metadata().await.unwrap();
    assert!(metadata.prepared_position().is_none());
    assert!(metadata.result_position().is_none());
    assert!(metadata.acceptance_mappings().unwrap().is_empty());
    drop(metadata);
    let streams = StreamSession::new(
        cold,
        oplog,
        StreamRegistrationInvocation::Local(target.idempotency_key),
        [],
    );
    let metadata = streams.current_control_metadata().await.unwrap();
    let reader_id = metadata
        .reader_id(&metadata.acceptance_mappings().unwrap()[0])
        .unwrap();
    assert_eq!(metadata.prepared_position(), Some(OplogIndex::INITIAL));
    assert_eq!(metadata.result_position(), Some(result_index));
    assert_eq!(
        metadata.consumer_record_count(reader_id),
        if overlay_before_fork { 2 } else { 1 }
    );
    assert_eq!(
        metadata.acceptance_mappings().unwrap()[0].source,
        local_mapping.source
    );
    drop(metadata);
    let history = streams.consumer_history(reader_id).await.unwrap();
    assert_eq!(
        history.events.len(),
        if overlay_before_fork { 2 } else { 1 }
    );
    assert_eq!(history.events[0].stream_id, continuation.stream_id);
    assert_eq!(
        history.events[0].payload,
        CommittedProducerStreamEventPayload::Value(consumer.value)
    );
    assert_eq!(history.events[0].nested_handles, vec![original.clone()]);
    assert_eq!(
        (history.after, history.terminal),
        if overlay_before_fork {
            (Some(unavailable), true)
        } else {
            (Some(offset), false)
        }
    );
    let projected = streams
        .producer
        .read_invocation_result_value(result_index, target.idempotency_key)
        .await
        .unwrap();
    assert_eq!(projected.value, result.value);
    assert_eq!(
        projected.stream_bindings[0].source,
        StreamRecordReference::Foreign(original)
    );
    assert_eq!(projected.stream_bindings[0].transport_stream_id, 19);
    let StreamSessionRecord::Prepared(prepared) = streams
        .session_record_at(OplogIndex::INITIAL)
        .await
        .unwrap()
    else {
        panic!("expected preparation")
    };
    assert_eq!(prepared.attempt.attempt_id, original_attempt);
    assert_eq!(prepared.attempt.session_key, source_session);
    let attachment = streams.attachment_key(&continuation, 1).unwrap();
    assert_eq!(
        streams
            .producer
            .commit_source_unavailable_overlay(None, attachment.clone(), reader_id, unavailable, 1,)
            .await
            .unwrap(),
        overlay_before_fork
    );
    let horizon = streams.oplog.current_oplog_index().await;
    let recovered = DurableStreamStore::load(
        streams.oplog.clone(),
        target.callee_environment_id,
        target.callee,
        target.callee_fingerprint,
        None,
    )
    .await
    .unwrap();
    assert!(
        recovered
            .commit_source_unavailable_overlay(None, attachment.clone(), reader_id, unavailable, 1,)
            .await
            .unwrap()
    );
    let mut conflicting_attachment = attachment.clone();
    conflicting_attachment.epoch = 7;
    assert!(
        recovered
            .commit_source_unavailable_overlay(
                None,
                conflicting_attachment.clone(),
                reader_id,
                unavailable,
                1,
            )
            .await
            .unwrap()
    );
    assert!(matches!(
        recovered
            .commit_source_unavailable_overlay(None, conflicting_attachment, reader_id, offset, 1,)
            .await,
        Err(StreamStoreError::AttachmentConflict)
    ));
    assert_eq!(streams.oplog.current_oplog_index().await, horizon);
    assert_eq!(
        recovered
            .consumer_source_unavailable(&attachment, reader_id)
            .await
            .unwrap(),
        Some(unavailable)
    );
    let replay = StreamSession::new(
        recovered,
        streams.oplog.clone(),
        StreamRegistrationInvocation::Local(target.idempotency_key),
        [],
    );
    let history = replay.consumer_history(reader_id).await.unwrap();
    assert_eq!(history.events.len(), 2);
    assert_eq!((history.after, history.terminal), (Some(unavailable), true));
}

#[test]
async fn session_payload_reader_rejects_malformed_records_and_wrong_locators() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let mut prepared = crate::services::worker_fork::lineage::tests::prepared(&identity.invocation);
    prepared.attempt.expected_callee_fingerprint = AgentFingerprint(Uuid::from_u128(987));
    let malformed = oplog
        .add(OplogEntry::StreamSession {
            timestamp: golem_common::model::Timestamp::now_utc(),
            entity_parent_start_index: None,
            record: OplogPayload::Inline(Box::new(StreamSessionRecord::Prepared(prepared))),
            summary: None,
            tool_contract: None,
        })
        .await
        .unwrap();
    assert!(
        producer
            .read_session_record(malformed)
            .await
            .unwrap_err()
            .to_string()
            .contains("malformed")
    );
    let wrong = oplog
        .add(OplogEntry::RecoverySucceeded {
            timestamp: golem_common::model::Timestamp::now_utc(),
        })
        .await
        .unwrap();
    assert!(
        producer
            .read_session_record(wrong)
            .await
            .unwrap_err()
            .to_string()
            .contains("non-session")
    );
}

#[test]
#[test_r::timeout("30s")]
async fn unbound_rpc_inputs_cancel_only_local_inputs_and_release_empty_drains() {
    for (cancel_before_drain, element_type) in [
        (false, SchemaType::u8()),
        (true, SchemaType::u8()),
        (false, SchemaType::u32()),
        (true, SchemaType::u32()),
    ] {
        let identity = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let mut mappings = Vec::new();
        for (index, kind) in [
            StreamSourceKind::AgentHostedInput,
            StreamSourceKind::ExternalInlineInput,
            StreamSourceKind::InvocationOutput,
            StreamSourceKind::AgentHostedInput,
        ]
        .into_iter()
        .enumerate()
        {
            let handle = producer
                .register(
                    None,
                    registration(
                        &identity,
                        StreamRegistrationCoordinate::Root {
                            invocation_id: identity.invocation.clone(),
                            root_kind: StreamRootKind::MethodInput,
                            recursive_value_path: vec![StreamValuePathStep::TupleElement(
                                index as u32,
                            )],
                        },
                        kind,
                    ),
                )
                .await
                .unwrap()
                .value;
            mappings.push(StreamSessionMappingRecord {
                transport_stream_id: index as u64,
                handle,
                role: SessionStreamRole::Input,
            });
        }
        let mut foreign = mappings[0].clone();
        foreign.transport_stream_id = 4;
        foreign.handle.producer = crate::test_agent_id("foreign");
        foreign.handle.stream_id = StreamId(Uuid::new_v4());
        mappings.push(foreign);
        let mut bindings = Vec::new();
        for mapping in &mappings[..4] {
            bindings.push(
                producer
                    .local_binding(mapping.transport_stream_id, &mapping.handle, mapping.role)
                    .await
                    .unwrap(),
            );
        }
        bindings.push(StreamBindingRecord::foreign(&mappings[4]));
        let streams = StreamSession::open(
            producer.clone(),
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            bindings,
        )
        .await
        .unwrap();
        let accepted = vec![mappings[3].clone()];
        let (publisher, endpoint) = test_output_stream_pair(4).unwrap();
        let lifecycle = endpoint.lifecycle();
        let drain = PendingOwnedStreamDrain {
            activity: None,
            handle: mappings[0].handle.clone(),
            endpoint,
            element_type: element_type.clone(),
            role: SessionStreamRole::Input,
        };
        if cancel_before_drain {
            streams.cancel_unbound_rpc_inputs(&accepted).await.unwrap();
        }
        let (waiting, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn({
            let streams = streams.clone();
            async move {
                let _ = waiting.send(());
                streams.wait_for_active_attachment(&drain.handle).await?;
                let (nested_tx, _nested_rx) = mpsc::unbounded_channel();
                streams
                    .drain_output(
                        drain,
                        Arc::new(SchemaGraph::anonymous(element_type)),
                        nested_tx,
                    )
                    .await
            }
        });
        ready.await.unwrap();
        streams.cancel_unbound_rpc_inputs(&accepted).await.unwrap();
        task.await.unwrap().unwrap();
        assert!(
            lifecycle
                .finished
                .load(std::sync::atomic::Ordering::Acquire)
        );
        drop(publisher);
        assert!(
            producer
                .stream_head(&mappings[0].handle)
                .await
                .unwrap()
                .closed
        );
        for mapping in &mappings[1..4] {
            let head = producer.stream_head(&mapping.handle).await.unwrap();
            assert_eq!(
                (head.offset, head.closed, head.cancelled),
                (None, false, false)
            );
        }
        let count = oplog.length().await;
        streams.cancel_unbound_rpc_inputs(&accepted).await.unwrap();
        assert_eq!(
            oplog.length().await,
            count,
            "unbound cancellation is idempotent"
        );
        drop(streams);
        drop(producer);
        let restarted = DurableStreamStore::load(
            oplog,
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        assert!(
            restarted
                .stream_head(&mappings[0].handle)
                .await
                .unwrap()
                .closed
        );
        let terminal = restarted
            .terminal_event(&mappings[0].handle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            terminal.terminal_origin,
            Some(StreamTerminalOrigin::Control)
        );
        assert_eq!(terminal.terminal_author, Some(StreamTerminalAuthor::Host));
        assert_eq!(
            terminal.payload,
            CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Failed(
                StreamError::Interrupted("unbound RPC input".into())
            ))
        );
    }
}

#[test]
#[test_r::timeout("30s")]
async fn cancelled_owned_input_replays_committed_items_before_closing() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: vec![],
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let values = [13, 41, 7];
    for (sequence, value) in values.into_iter().enumerate() {
        producer
            .write_items(
                None,
                handle.stream_id,
                sequence as u64,
                StreamItemsPayload::Values(vec![
                    ProtoSchemaValue {
                        value: Some(schema_value::Value::U64Value(value)),
                    }
                    .encode_to_vec(),
                ]),
            )
            .await
            .unwrap();
    }
    producer
        .cancel_unbound_rpc_input(&identity.invocation, &handle)
        .await
        .unwrap();
    let committed = oplog.length().await;
    drop(producer);
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    let (publisher, endpoint) = test_output_stream_pair(1).unwrap();
    let (nested_tx, _nested_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        streams
            .drain_output(
                PendingOwnedStreamDrain {
                    activity: None,
                    handle,
                    endpoint,
                    element_type: SchemaType::u64(),
                    role: SessionStreamRole::Input,
                },
                Arc::new(SchemaGraph::anonymous(SchemaType::u64())),
                nested_tx,
            )
            .await
    });
    for value in values {
        publisher
            .publish_item(SchemaValue::U64(value))
            .await
            .unwrap();
    }
    let _ = publisher.publish_item(SchemaValue::U64(99)).await;
    task.await.unwrap().unwrap();
    assert_eq!(oplog.length().await, committed);
}

#[test]
async fn session_value_maps_canonical_indices_to_binding_local_transport_ids() {
    let identity = identity();
    let producer = DurableStreamStore::load(
        Arc::new(TestOplog::default()),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let mut mappings = Vec::new();
    for (index, transport_stream_id) in [91, 7].into_iter().enumerate() {
        let handle = producer
            .register(
                None,
                registration(
                    &identity,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: identity.invocation.clone(),
                        root_kind: StreamRootKind::MethodResult,
                        recursive_value_path: vec![StreamValuePathStep::RecordField(index as u32)],
                    },
                    StreamSourceKind::InvocationOutput,
                ),
            )
            .await
            .unwrap()
            .value;
        mappings.push(StreamSessionMappingRecord {
            transport_stream_id,
            handle,
            role: SessionStreamRole::Output,
        });
    }
    let reference = |stream_id| ProtoSchemaValue {
        value: Some(schema_value::Value::StreamReference(
            SchemaValueStreamReference { stream_id },
        )),
    };
    let record = StreamSessionRemoteResultRecord {
        format_version: DURABLE_STREAM_FORMAT_VERSION,
        session_key: StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        result: ProtoSchemaValue {
            value: Some(schema_value::Value::ListValue(ListValue {
                elements: vec![reference(0), reference(1)],
            })),
        }
        .encode_to_vec(),
        stream_mappings: mappings.iter().map(StreamBindingRecord::foreign).collect(),
    };
    let value = SessionValue::from_persisted(&producer, OplogIndex::from_u64(29), record.clone())
        .await
        .unwrap();
    assert_eq!(
        value.value,
        ProtoSchemaValue {
            value: Some(schema_value::Value::ListValue(ListValue {
                elements: vec![reference(91), reference(7)],
            })),
        }
    );
    assert_eq!(value.mappings, mappings);
    let encoded = value.proto_mappings();
    assert_eq!(
        encoded
            .iter()
            .map(|mapping| mapping.transport_stream_id)
            .collect::<Vec<_>>(),
        vec![91, 7]
    );
    assert_eq!(
        encoded
            .into_iter()
            .map(durable_stream_mapping_from_proto)
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        mappings
    );

    let invalid = StreamSessionRemoteResultRecord {
        result: reference(2).encode_to_vec(),
        ..record
    };
    let error = SessionValue::from_persisted(&producer, OplogIndex::from_u64(29), invalid)
        .await
        .expect_err("a result that names an unmapped handle is corrupt history");
    let SessionError::Unreadable(unreadable) = error else {
        panic!("a corrupt stored result must fail its agent, got {error:?}");
    };
    assert_eq!(unreadable.agent_id, identity.agent_id);
    assert!(!unreadable.is_transient());
    assert!(
        unreadable
            .error
            .to_string()
            .contains("invalid durable invocation result at oplog index 29: "),
        "{unreadable}"
    );
}

#[test]
fn system_durable_stream_cancellation_is_a_permanent_stream_error() {
    let terminal = StreamTerminal::Failed(StreamError::Interrupted("source stopped".to_string()));
    let error = durable_stream_cancel_error(StreamTerminalAuthor::Host, terminal.clone());

    let typed = error
        .downcast_ref::<crate::durable_host::stream_bus::StreamTerminalError>()
        .expect("system stream cancellation must retain its terminal");
    assert_eq!(typed.authored_by, StreamTerminalAuthor::Host);
    assert_eq!(typed.terminal, terminal);
    assert_eq!(
        error.downcast_ref::<ClassifiedHostError>().unwrap().kind,
        HostFailureKind::Permanent
    );
    assert!(error.to_string().contains("Interrupted"));
}

struct TestConsumerJournal(Arc<dyn Oplog>);

#[test]
async fn unattributed_native_tool_client_result_stays_in_its_session_journal() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let mut prepared = crate::services::worker_fork::lineage::tests::prepared(&identity.invocation);
    prepared.attempt.invocation.target = PersistedInvocationTarget::ExternalTool {
        tool_name: "native".into(),
        command_path: vec!["run".into()],
    };
    producer
        .append_session_record(None, StreamSessionRecord::Prepared(prepared))
        .await
        .unwrap();
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    let output = golem_common::model::tool::RecordedToolInvocationOutput {
        outcome: Err(golem_common::model::tool::SerializableToolRpcError::Denied(
            "native".into(),
        )),
        stdout: None,
        stderr: None,
    };
    let value = golem_common::schema::IntoSchema::to_value(&output);
    streams
        .materialize_tool_output(output, None, ComponentRevision::INITIAL)
        .await
        .unwrap();
    let reference = streams.remote_result_reference().await.unwrap().unwrap();
    assert!(matches!(
        oplog.read(TEST_READ, reference.index).await.unwrap(),
        OplogEntry::StreamSession {
            entity_parent_start_index: None,
            ..
        }
    ));
    let reloaded = StreamSession::new(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    assert_eq!(
        reloaded.resolve_remote_result(&reference).await.unwrap(),
        value
    );
    // Session completion reads the result through the session's result position.
    let OplogEntry::StreamSession { record, .. } =
        oplog.read(TEST_READ, reference.index).await.unwrap()
    else {
        panic!("the remote result reference must name a session record");
    };
    let StreamSessionRecord::RemoteResult(recorded) = oplog.download_payload(record).await.unwrap()
    else {
        panic!("the remote result reference must name a RemoteResult record");
    };
    let result = local_result(&reloaded).await.unwrap().unwrap();
    assert_eq!(result.value, recorded.result);
    assert_eq!(result.stream_bindings, recorded.stream_mappings);
}

#[async_trait::async_trait]
#[golem_async_trait::region_simple]
impl DurableStreamConsumerJournal for TestConsumerJournal {
    async fn commit(&self) -> Result<(), SessionError> {
        self.0.commit(CommitLevel::Always).await.unwrap();
        Ok(())
    }

    async fn committed_finished_index(
        &self,
        _session: &StreamSessionKey,
    ) -> Result<Option<OplogIndex>, SessionError> {
        Ok(None)
    }
}

async fn append_prepared_pending(
    producer: &DurableStreamStore,
    oplog: &TestOplog,
    identity: &TestIdentity,
    attachment_id: AttachmentId,
    attempt_id: AttemptId,
    handle: &DurableStreamHandle,
    role: SessionStreamRole,
) -> OplogIndex {
    let stream_mappings = if role == SessionStreamRole::Input {
        vec![StreamSessionMappingRecord {
            transport_stream_id: 7,
            handle: handle.clone(),
            role,
        }]
    } else {
        Vec::new()
    };
    let mut bindings = Vec::new();
    for mapping in &stream_mappings {
        bindings.push(if producer.owns_handle_identity(&mapping.handle) {
            local_binding(producer, mapping).await
        } else {
            StreamBindingRecord::foreign(mapping)
        });
    }
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Prepared(StreamSessionPreparedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                public_session_id: identity.invocation.idempotency_key.to_string(),
                route_scope: None,
                session_key: identity.invocation.idempotency_key,
                expiry_policy: StreamSessionExpiryPolicy::None,
                expiry_deadline_millis: None,
                attempt: StartAttemptDescriptor {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: identity.invocation.clone(),
                    attachment_id,
                    expected_callee_fingerprint: identity.fingerprint,
                    attempt_id,
                    invocation: PersistedStreamInvocationDescriptor {
                        format_version: DURABLE_STREAM_FORMAT_VERSION,
                        session_key: identity.invocation.clone(),
                        target_component_revision: ComponentRevision::INITIAL,
                        target: PersistedInvocationTarget::AgentMethod {
                            method_name: "consume".to_string(),
                        },
                        invocation_value: vec![1],
                        stream_handles: stream_mappings
                            .iter()
                            .map(|mapping| mapping.handle.clone())
                            .collect(),
                        execution_config: vec![2],
                        effective_identity: vec![3],
                    },
                    effective_identity: vec![3],
                    live_join_buffer_events: 8,
                },
                stream_mappings: bindings,
            }),
        )
        .await
        .unwrap();
    oplog
        .add(OplogEntry::pending_agent_invocation(
            None,
            identity.invocation.idempotency_key,
            Box::new(InvocationRequestOperation::SaveSnapshot),
            OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::SaveSnapshot {
                caller: golem_common::model::caller::Caller::anonymous(),
            })),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
            Default::default(),
            true,
            None,
        ))
        .await
        .expect("oplog write")
}

fn assert_finished_output_end(end: &golem_api_grpc::proto::golem::worker::StreamEnd) {
    assert_eq!(
        end.direction,
        golem_api_grpc::proto::golem::worker::StreamDirection::Output as i32
    );
    assert_eq!(
        StreamTerminal::try_from(end.outcome.clone().expect("stream end has an outcome")).unwrap(),
        StreamTerminal::Finished
    );
}

#[test]
async fn mapping_records_preserve_construction_and_insertion_rules() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let first = StreamSessionMappingRecord {
        transport_stream_id: 7,
        handle: handle.clone(),
        role: SessionStreamRole::Input,
    };
    let last = StreamSessionMappingRecord {
        role: SessionStreamRole::Output,
        ..first.clone()
    };
    let streams = StreamSession::new(
        producer,
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [first.clone(), last.clone()],
    );

    assert_eq!(streams.mapping(7), Some(last.clone()));
    assert!(streams.insert_mapping(last).is_ok());
    assert!(streams.insert_mapping(first.clone()).is_err());
    assert!(
        streams
            .insert_mapping(StreamSessionMappingRecord {
                transport_stream_id: 8,
                ..first.clone()
            })
            .is_ok()
    );
    assert!(
        streams
            .insert_mapping(StreamSessionMappingRecord {
                transport_stream_id: 9,
                role: SessionStreamRole::Output,
                ..first
            })
            .is_ok()
    );
}

#[test]
#[test_r::timeout("30s")]
async fn output_coordinator_collects_cancelled_children_after_suspension_commit() {
    use crate::durable_host::stream_transport::accounted_output_stream_pair;
    use crate::worker::suspension::OwnerSuspension;
    use crate::worker::suspension::tests::{blocked_timer, commit_now, eligible_now};

    let owner = OwnerSuspension::new();
    let (runtime, _, _timer) = blocked_timer(
        &owner,
        std::time::Instant::now() + std::time::Duration::from_secs(60),
    );
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let streams = StreamSession::new(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    )
    .with_runtime_source(Some(runtime.source()));
    let (consumer, stream) = accounted_output_stream_pair(
        2,
        Arc::new(|| true),
        Some(runtime.source()),
        Box::pin(std::future::pending()),
        None,
    )
    .unwrap();
    let endpoint = stream.take_host_endpoint::<LiveStreamEndpoint>().unwrap();
    let lifecycle = endpoint.lifecycle();
    let drain = PendingOwnedStreamDrain {
        activity: streams.drain_activity(&endpoint),
        handle,
        endpoint,
        element_type: SchemaType::u32(),
        role: SessionStreamRole::Output,
    };
    assert!(!eligible_now(&owner), "unpolled child must veto");
    let coordinator_activity = runtime.external_activity();
    let entries = oplog.length().await;
    let mut coordinator = Box::pin(streams.drain_materialized_result(
        vec![drain],
        Arc::new(SchemaGraph::anonymous(SchemaType::u32())),
        Some(runtime.source()),
        Some(coordinator_activity),
        false,
    ));
    while !eligible_now(&owner) {
        assert!(futures::poll!(coordinator.as_mut()).is_pending());
        tokio::task::yield_now().await;
    }
    assert!(commit_now(&owner));
    lifecycle.abort();
    coordinator.await.unwrap();
    assert_eq!(
        oplog.length().await,
        entries,
        "cleanup must not invent a terminal"
    );
    drop(consumer);
}

#[test]
async fn guest_owned_u8_output_uses_the_packed_durable_path() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let entries_before_output = oplog.length().await.unwrap();
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    let (publisher, endpoint) = test_output_stream_pair(4).unwrap();
    let (nested_tx, _nested_rx) = mpsc::unbounded_channel();
    let drain = PendingOwnedStreamDrain {
        activity: None,
        handle: handle.clone(),
        endpoint,
        element_type: SchemaType::u8(),
        role: SessionStreamRole::Output,
    };
    let drain_task = tokio::spawn(async move {
        streams
            .drain_output(
                drain,
                Arc::new(SchemaGraph::anonymous(SchemaType::u8())),
                nested_tx,
            )
            .await
    });

    publisher.publish_item(SchemaValue::U8(10)).await.unwrap();
    publisher.publish_item(SchemaValue::U8(11)).await.unwrap();
    publisher.publish_end().await.unwrap();
    drain_task.await.unwrap().unwrap();
    assert_eq!(
        oplog.length().await.unwrap(),
        entries_before_output + 2,
        "consecutive guest u8 values must share one durable item batch"
    );

    let mut reader = producer.catch_up(handle, None).await.unwrap();
    assert!(matches!(
        reader.next().await.unwrap().unwrap().payload,
        CommittedProducerStreamEventPayload::PackedU8(10)
    ));
    assert!(matches!(
        reader.next().await.unwrap().unwrap().payload,
        CommittedProducerStreamEventPayload::PackedU8(11)
    ));
    assert!(matches!(
        reader.next().await.unwrap().unwrap().payload,
        CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Finished)
    ));
}

#[test]
#[test_r::timeout("30s")]
async fn output_drains_preserve_typed_terminals_authors_and_source_origin() {
    use golem_schema::schema::IntoTypedSchemaValue;
    let terminals = [
        StreamTerminal::Finished,
        StreamTerminal::Failed(StreamError::Failed(
            (73u32, "rejected".to_string())
                .into_typed_schema_value()
                .unwrap()
                .into(),
        )),
        StreamTerminal::Failed(StreamError::Trapped("trap".into())),
        StreamTerminal::Failed(StreamError::Cancelled),
        StreamTerminal::Failed(StreamError::Abandoned),
        StreamTerminal::Failed(StreamError::Interrupted("source unavailable".into())),
        StreamTerminal::Failed(StreamError::ResourceExhausted("memory".into())),
        StreamTerminal::ConsumerCancelled {
            details: Some("reader stopped".into()),
        },
    ];
    for packed in [false, true] {
        for terminal in &terminals {
            for authored_by in [
                StreamTerminalAuthor::Guest,
                StreamTerminalAuthor::Host,
                StreamTerminalAuthor::Protocol,
            ] {
                let identity = identity();
                let oplog = Arc::new(TestOplog::default());
                let producer = DurableStreamStore::load(
                    oplog.clone(),
                    identity.environment_id,
                    identity.agent_id,
                    identity.fingerprint,
                    None,
                )
                .await
                .unwrap();
                let handle = producer
                    .register(
                        None,
                        registration(
                            &identity,
                            StreamRegistrationCoordinate::Root {
                                invocation_id: identity.invocation.clone(),
                                root_kind: StreamRootKind::MethodResult,
                                recursive_value_path: Vec::new(),
                            },
                            StreamSourceKind::InvocationOutput,
                        ),
                    )
                    .await
                    .unwrap()
                    .value;
                let attachment_id = AttachmentId::primary(
                    identity.environment_id,
                    &identity.agent_id,
                    &identity.invocation.idempotency_key,
                )
                .unwrap();
                let attempt_id = AttemptId::fresh();
                let pending_invocation_oplog_index = append_prepared_pending(
                    &producer,
                    &oplog,
                    &identity,
                    attachment_id,
                    attempt_id,
                    &handle,
                    SessionStreamRole::Output,
                )
                .await;
                producer
                    .append_session_record(
                        None,
                        StreamSessionRecord::Attached(StreamSessionAttachedRecord {
                            format_version: DURABLE_STREAM_FORMAT_VERSION,
                            session_key: identity.invocation.idempotency_key,
                            acceptance: oplog
                                .session_acceptance(&identity.invocation.idempotency_key),
                            attachment_id,
                            attempt_id,
                            epoch: 1,
                            pending_invocation_oplog_index,
                        }),
                    )
                    .await
                    .unwrap();
                let streams = StreamSession::new(
                    producer.clone(),
                    oplog.clone(),
                    StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
                    [],
                );
                let element_type = if packed {
                    SchemaType::u8()
                } else {
                    SchemaType::u32()
                };
                let mut recorded_length = None;
                let mut terminal_offset = None;
                for _ in 0..2 {
                    let (publisher, endpoint) = test_output_stream_pair(2).unwrap();
                    publisher
                        .publish_item(if packed {
                            SchemaValue::U8(17)
                        } else {
                            SchemaValue::U32(17)
                        })
                        .await
                        .unwrap();
                    publisher
                        .publish_terminal(authored_by, terminal.clone())
                        .await
                        .unwrap();
                    let (nested_tx, _nested_rx) = mpsc::unbounded_channel();
                    streams
                        .drain_output(
                            PendingOwnedStreamDrain {
                                activity: None,
                                handle: handle.clone(),
                                endpoint,
                                element_type: element_type.clone(),
                                role: SessionStreamRole::Output,
                            },
                            Arc::new(SchemaGraph::anonymous(element_type.clone())),
                            nested_tx,
                        )
                        .await
                        .unwrap();
                    let mut reader = producer.catch_up(handle.clone(), None).await.unwrap();
                    assert!(!reader.next().await.unwrap().unwrap().is_terminal());
                    let recorded = reader.next().await.unwrap().unwrap();
                    assert_eq!(
                        recorded.payload,
                        CommittedProducerStreamEventPayload::Terminal(terminal.clone())
                    );
                    assert_eq!(recorded.terminal_author, Some(authored_by));
                    assert_eq!(recorded.terminal_origin, Some(StreamTerminalOrigin::Source));
                    terminal_offset = Some(recorded.offset);
                    assert!(reader.next().await.unwrap().is_none());
                    let length = oplog.length().await.unwrap();
                    if let Some(previous) = recorded_length.replace(length) {
                        assert_eq!(
                            length, previous,
                            "replayed drain must not append another terminal"
                        );
                    }
                }
                let session_key = streams.session_reference.clone();
                drop(streams);
                drop(producer);
                let recovered = DurableStreamStore::load(
                    oplog.clone(),
                    identity.environment_id,
                    identity.agent_id,
                    identity.fingerprint,
                    None,
                )
                .await
                .unwrap();
                let binding = recovered
                    .local_binding(7, &handle, SessionStreamRole::Output)
                    .await
                    .unwrap();
                let streams = StreamSession::open(recovered, oplog, session_key, [binding])
                    .await
                    .unwrap()
                    .with_attachment(1, attempt_id);
                let (responses, mut received) = InvocationSessionSender::channel(4);
                streams
                    .pump_output_streams_from(&HashMap::new(), &[7], &[7], &responses)
                    .await
                    .unwrap();
                drop(responses);
                assert!(matches!(
                    received.recv().await.unwrap().unwrap().response,
                    Some(invocation_response::Response::OutputItem(_))
                ));
                let response = received.recv().await.unwrap().unwrap();
                let response = golem_api_grpc::proto::golem::worker::InvocationResponse::decode(
                    response.encode_to_vec().as_slice(),
                )
                .unwrap();
                let Some(invocation_response::Response::StreamEnd(end)) = response.response else {
                    panic!("cold output recovery must preserve the terminal");
                };
                assert_eq!(end.transport_stream_id, 7);
                assert_eq!(end.producer_sequence, 1);
                assert_eq!(end.durable_stream_id, Some(handle.stream_id.0.into()));
                assert_eq!(
                    end.durable_offset,
                    terminal_offset.unwrap().as_bytes().to_vec()
                );
                assert_eq!(end.epoch, streams.attachment_epoch());
                assert_eq!(
                    end.direction,
                    golem_api_grpc::proto::golem::worker::StreamDirection::Output as i32
                );
                assert_eq!(
                    StreamTerminalAuthor::try_from(
                        golem_api_grpc::proto::golem::worker::StreamTerminalAuthor::try_from(
                            end.authored_by,
                        )
                        .unwrap(),
                    )
                    .unwrap(),
                    authored_by
                );
                assert_eq!(
                    StreamTerminal::try_from(end.outcome.unwrap()).unwrap(),
                    *terminal
                );
                assert!(received.recv().await.is_none());
            }
        }
    }
}

#[test]
#[test_r::timeout("30s")]
async fn guest_byte_drain_after_partial_fork_replays_prefix_and_resumes_suffix() {
    use crate::services::oplog::DurableStreamOplogRecord;
    use crate::services::worker_fork::lineage::tests::prepared;

    async fn drain_bytes(
        producer: Arc<DurableStreamStore>,
        oplog: Arc<TestOplog>,
        handle: DurableStreamHandle,
    ) {
        let streams = StreamSession::new(
            producer,
            oplog,
            StreamRegistrationInvocation::Local(handle.source_invocation.idempotency_key),
            [],
        );
        let (publisher, endpoint) = test_output_stream_pair(4).unwrap();
        let (nested_tx, _nested_rx) = mpsc::unbounded_channel();
        let drain = PendingOwnedStreamDrain {
            activity: None,
            handle,
            endpoint,
            element_type: SchemaType::u8(),
            role: SessionStreamRole::Output,
        };
        let (result, ()) = tokio::join!(
            streams.drain_output(
                drain,
                Arc::new(SchemaGraph::anonymous(SchemaType::u8())),
                nested_tx,
            ),
            async {
                for byte in [5, 19, 83] {
                    publisher.publish_item(SchemaValue::U8(byte)).await.unwrap();
                }
                publisher.publish_end().await.unwrap();
            }
        );
        result.unwrap();
    }

    let source_identity = identity();
    let source_oplog = Arc::new(TestOplog::default());
    let source = DurableStreamStore::load(
        source_oplog.clone(),
        source_identity.environment_id,
        source_identity.agent_id,
        source_identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    source
        .append_session_record(
            None,
            StreamSessionRecord::Prepared(prepared(&source_identity.invocation)),
        )
        .await
        .unwrap();
    let handle = source
        .register(
            None,
            registration(
                &source_identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: source_identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: vec![],
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    drain_bytes(source.clone(), source_oplog.clone(), handle.clone()).await;
    let original = source.read_segment(&handle, None, None).await.unwrap();
    assert_eq!(original.len(), 4);
    assert_eq!(original[1].offset.sub_index(), 1);
    assert_eq!(
        original[0].offset.producer_oplog_index(),
        original[2].offset.producer_oplog_index(),
        "all three bytes must be in the batch that the fork cuts"
    );
    let retained = original[1].offset;
    let cut_index = retained.producer_oplog_index();
    let mut target_identity = identity();
    target_identity.agent_id = crate::test_agent_id("fork");
    target_identity.fingerprint = AgentFingerprint(Uuid::from_u128(4));
    let source_owner = OwnedAgentId::new(source_identity.environment_id, &source_identity.agent_id);
    let target_owner = OwnedAgentId::new(source_identity.environment_id, &target_identity.agent_id);
    let cut = DurableStreamStore::prepare_fork_cut(
        source_oplog.as_ref(),
        (&source_owner, source_identity.fingerprint),
        (&target_owner, target_identity.fingerprint),
        source_oplog.current_oplog_index().await,
        cut_index,
        Some((handle.stream_id, Some(retained))),
        [0; 32],
        false,
    )
    .await
    .unwrap();
    let fork_stream_id = cut.selected_stream_id.unwrap();
    let fork_oplog = Arc::new(TestOplog::default());
    for (_, entry) in source_oplog
        .read_exact(
            TEST_READ,
            OplogIndex::INITIAL,
            cut_index.as_u64() - OplogIndex::INITIAL.as_u64() + 1,
        )
        .await
        .unwrap()
    {
        fork_oplog.add(entry).await.unwrap();
    }
    fork_oplog
        .add(
            DurableStreamOplogRecord::Session(None, Box::new(StreamSessionRecord::ForkCut(cut)))
                .into_inline_entry(),
        )
        .await
        .unwrap();
    fork_oplog.commit(CommitLevel::Always).await.unwrap();
    let fork = DurableStreamStore::load(
        fork_oplog.clone(),
        target_owner.environment_id,
        target_owner.agent_id,
        target_identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let fork_handle = fork
        .materialize_binding(&StreamBindingRecord {
            transport_stream_id: 0,
            source: StreamRecordReference::Local(fork_stream_id),
            role: SessionStreamRole::Output,
        })
        .await
        .unwrap()
        .handle;
    let prefix = fork.read_segment(&fork_handle, None, None).await.unwrap();
    assert_eq!(prefix.len(), 2);
    assert_eq!(
        prefix[0].payload,
        CommittedProducerStreamEventPayload::PackedU8(5)
    );
    assert_eq!(
        prefix[1].payload,
        CommittedProducerStreamEventPayload::PackedU8(19)
    );
    assert!(!fork.stream_head(&fork_handle).await.unwrap().closed);

    drain_bytes(fork.clone(), fork_oplog, fork_handle.clone()).await;
    let replayed = fork.read_segment(&fork_handle, None, None).await.unwrap();
    assert_eq!(replayed.len(), 4);
    assert_eq!(replayed[0], prefix[0]);
    assert_eq!(replayed[1], prefix[1]);
    assert_eq!(
        replayed[2].payload,
        CommittedProducerStreamEventPayload::PackedU8(83)
    );
    assert_eq!(replayed[2].producer_sequence, 2);
    assert!(replayed[2].offset.producer_oplog_index() > cut_index);
    assert_eq!(
        replayed[3].payload,
        CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Finished)
    );
    assert_eq!(
        source.read_segment(&handle, None, None).await.unwrap(),
        original
    );
}

#[test]
#[test_r::timeout("30s")]
async fn materialized_output_releases_admission_and_survives_abandoned_response() {
    for invocation_owned in [false, true] {
        let identity = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let streams = StreamSession::new(
            producer.clone(),
            oplog,
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [],
        );
        let (publisher, endpoint) = test_output_stream_pair(4).unwrap();
        let mut tasks = crate::worker::tasks::NativeReconstructionTasks::new(
            &crate::worker::tasks::WorkerTasks::default(),
        )
        .unwrap();
        let root = SchemaType::stream(Some(SchemaType::u8()));
        let graph = SchemaGraph::anonymous(root.clone());
        let value = SchemaValue::Stream(SchemaValueStream::from_host_endpoint(endpoint));
        let materialization = if invocation_owned {
            let response = streams
                .spawn_materialize_result(
                    value,
                    &graph,
                    &root,
                    ComponentRevision::INITIAL,
                    None,
                    &tasks.spawner(),
                )
                .unwrap();
            drop(response);
            None
        } else {
            let task_streams = streams.clone();
            Some(tokio::spawn(async move {
                task_streams
                    .materialize_result(value, &graph, &root, ComponentRevision::INITIAL)
                    .await
            }))
        };
        streams.wait_persisted_result().await.unwrap();
        let binding = local_result(&streams)
            .await
            .unwrap()
            .unwrap()
            .stream_bindings[0]
            .clone();
        let handle = producer.materialize_binding(&binding).await.unwrap().handle;

        // The live drain must leave all sixteen normal operation slots available.
        // Hold them in completions, since durable mutation bodies execute serially.
        let admitted = Arc::new(tokio::sync::Barrier::new(17));
        let mut operations = tokio::task::JoinSet::new();
        for _ in 0..16 {
            let producer = producer.clone();
            let admitted = admitted.clone();
            operations.spawn(async move {
                producer
                    .run_admitted(None, 0, false, move |_, _admission| async move {
                        admitted.wait().await;
                        Ok::<_, SessionError>(())
                    })
                    .await
            });
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), admitted.wait())
            .await
            .expect("a long-lived output drain retained mutation admission");
        while let Some(result) = operations.join_next().await {
            result.unwrap().unwrap();
        }
        if let Some(materialization) = materialization {
            materialization.abort();
            assert!(materialization.await.unwrap_err().is_cancelled());
        }

        publisher.publish_item(SchemaValue::U8(37)).await.unwrap();
        publisher.publish_item(SchemaValue::U8(81)).await.unwrap();
        publisher.publish_end().await.unwrap();
        let mut reader = producer.catch_up(handle, None).await.unwrap();
        for expected in [37, 81] {
            assert_eq!(
                reader.next().await.unwrap().unwrap().payload,
                CommittedProducerStreamEventPayload::PackedU8(expected)
            );
        }
        assert_eq!(
            reader.next().await.unwrap().unwrap().payload,
            CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Finished)
        );
        tasks.seal_and_drain().await.unwrap();
    }
}

#[test]
#[test_r::timeout("30s")]
async fn invocation_owned_output_abort_is_not_a_durable_terminal() {
    for nested in [false, true] {
        let identity = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let streams = StreamSession::new(
            producer.clone(),
            oplog,
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [],
        );
        let tasks = crate::worker::tasks::NativeReconstructionTasks::new(
            &crate::worker::tasks::WorkerTasks::default(),
        )
        .unwrap();
        let (publisher, endpoint) = test_output_stream_pair(1).unwrap();
        let lifecycle = endpoint.lifecycle();
        let item = if nested {
            SchemaType::stream(Some(SchemaType::u32()))
        } else {
            SchemaType::u8()
        };
        let root = SchemaType::stream(Some(item));
        let response = streams
            .spawn_materialize_result(
                SchemaValue::Stream(SchemaValueStream::from_host_endpoint(endpoint)),
                &SchemaGraph::anonymous(root.clone()),
                &root,
                ComponentRevision::INITIAL,
                None,
                &tasks.spawner(),
            )
            .unwrap();
        response.await.unwrap().unwrap();
        let binding = local_result(&streams)
            .await
            .unwrap()
            .unwrap()
            .stream_bindings[0]
            .clone();
        let handle = producer.materialize_binding(&binding).await.unwrap().handle;
        if nested {
            let (_child_publisher, child) = test_output_stream_pair(1).unwrap();
            let child_lifecycle = child.lifecycle();
            publisher
                .publish_item(SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
                    child,
                )))
                .await
                .unwrap();
            publisher.publish_end().await.unwrap();
            let mut reader = producer.catch_up(handle.clone(), None).await.unwrap();
            assert!(matches!(
                reader.next().await.unwrap().unwrap().payload,
                CommittedProducerStreamEventPayload::Value(_)
            ));
            assert_eq!(
                reader.next().await.unwrap().unwrap().payload,
                CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Finished)
            );
            child_lifecycle.abort();
        } else {
            lifecycle.abort();
        }
        let error = tasks.monitor().drain().await.unwrap_err();
        assert!(matches!(
            error,
            WorkerExecutorError::RecoveryRequired { .. }
        ));
        assert_eq!(
            producer.terminal_event(&handle).await.unwrap().is_some(),
            nested
        );
    }
}

#[test]
#[test_r::timeout("30s")]
async fn invocation_owned_materialization_revokes_work_waiting_for_admission() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let entered = Arc::new(tokio::sync::Barrier::new(17));
    let release = Arc::new(tokio::sync::Barrier::new(17));
    let mut operations = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let producer = producer.clone();
        let entered = entered.clone();
        let release = release.clone();
        operations.spawn(async move {
            producer
                .run_admitted(None, 0, false, move |_, _admission| async move {
                    entered.wait().await;
                    release.wait().await;
                    Ok::<_, SessionError>(())
                })
                .await
        });
    }
    entered.wait().await;
    let streams = StreamSession::new(
        producer.clone(),
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    let worker_tasks = crate::worker::tasks::WorkerTasks::default();
    let mut tasks = crate::worker::tasks::NativeReconstructionTasks::new(&worker_tasks).unwrap();
    let spawner = tasks.spawner();
    let (publisher, endpoint) = test_output_stream_pair(1).unwrap();
    let root = SchemaType::stream(Some(SchemaType::u8()));
    let response = streams
        .spawn_materialize_result(
            SchemaValue::Stream(SchemaValueStream::from_host_endpoint(endpoint)),
            &SchemaGraph::anonymous(root.clone()),
            &root,
            ComponentRevision::INITIAL,
            None,
            &spawner,
        )
        .unwrap();
    tasks.abort_and_join().await;
    assert!(response.await.is_err());
    assert!(publisher.publish_item(SchemaValue::U8(29)).await.is_err());
    assert!(
        streams
            .spawn_materialize_result(
                SchemaValue::U8(41),
                &SchemaGraph::anonymous(SchemaType::u8()),
                &SchemaType::u8(),
                ComponentRevision::INITIAL,
                None,
                &spawner,
            )
            .is_err()
    );
    release.wait().await;
    while let Some(result) = operations.join_next().await {
        result.unwrap().unwrap();
    }
    assert!(local_result(&streams).await.unwrap().is_none());
}

#[test]
#[test_r::timeout("30s")]
async fn invocation_output_owner_abort_after_commit_cannot_start_a_late_drain() {
    use crate::durable_host::durable_stream::DurableStreamCommit;
    use std::sync::atomic::AtomicBool;

    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let committed = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let commit: DurableStreamCommit = Arc::new({
        let oplog = oplog.clone();
        let committed = committed.clone();
        let release = release.clone();
        let first = Arc::new(AtomicBool::new(true));
        move |receipt| {
            let oplog = oplog.clone();
            let committed = committed.clone();
            let release = release.clone();
            let first = first.clone();
            Box::pin(async move {
                oplog.commit(CommitLevel::Always).await.unwrap();
                if first.swap(false, Ordering::AcqRel) {
                    committed.notify_one();
                    release.acquire().await.unwrap().forget();
                }
                if let Some(receipt) = receipt {
                    let _ = receipt.send(Ok(()));
                }
            })
        }
    });
    let producer = DurableStreamStore::load_with_commit(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
        commit,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    let worker_tasks = crate::worker::tasks::WorkerTasks::default();
    let mut owner = crate::worker::tasks::NativeReconstructionTasks::new(&worker_tasks).unwrap();
    let (publisher, endpoint) = test_output_stream_pair(1).unwrap();
    let lifecycle = endpoint.lifecycle();
    let root = SchemaType::stream(Some(SchemaType::u8()));
    let response = streams
        .spawn_materialize_result(
            SchemaValue::Stream(SchemaValueStream::from_host_endpoint(endpoint)),
            &SchemaGraph::anonymous(root.clone()),
            &root,
            ComponentRevision::INITIAL,
            None,
            &owner.spawner(),
        )
        .unwrap();
    committed.notified().await;
    assert!(oplog.committed_length() > 0);
    owner.abort_and_join().await;
    assert!(response.await.is_err());
    release.add_permits(1);
    lifecycle.cancelled().await;

    let binding = local_result(&streams)
        .await
        .unwrap()
        .expect("accepted mappings survive cancellation of their observer")
        .stream_bindings[0]
        .clone();
    assert!(publisher.publish_item(SchemaValue::U8(67)).await.is_err());
    let handle = producer.materialize_binding(&binding).await.unwrap().handle;
    assert!(
        producer
            .read_segment(&handle, None, None)
            .await
            .unwrap()
            .is_empty()
    );
    drop(owner);
    worker_tasks.stop_and_wait().await.unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn result_drains_buffered_nested_streams_without_a_guest_driver() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer.clone(),
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    let (root_publisher, root_endpoint) = test_output_stream_pair(1).unwrap();
    let (child_publisher, child_endpoint) = test_output_stream_pair(1).unwrap();
    child_publisher
        .publish_item(SchemaValue::U8(17))
        .await
        .unwrap();
    let child_write = child_publisher.publish_item(SchemaValue::U8(83));
    tokio::pin!(child_write);
    assert!(futures::poll!(&mut child_write).is_pending());
    root_publisher
        .publish_item(SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
            child_endpoint,
        )))
        .await
        .unwrap();
    let root_end = root_publisher.publish_end();
    tokio::pin!(root_end);
    assert!(futures::poll!(&mut root_end).is_pending());

    // Both publishers are blocked before any result stream has a durable drainer.
    // Materialization must activate the root and discover its child without a Store.
    let materialization = tokio::spawn({
        let streams = streams.clone();
        async move {
            let root = SchemaType::stream(Some(SchemaType::stream(Some(SchemaType::u8()))));
            streams
                .materialize_result(
                    SchemaValue::Stream(SchemaValueStream::from_host_endpoint(root_endpoint)),
                    &SchemaGraph::anonymous(root.clone()),
                    &root,
                    ComponentRevision::INITIAL,
                )
                .await
        }
    });
    root_end.await.unwrap();
    child_write.await.unwrap();
    child_publisher.publish_end().await.unwrap();
    materialization.await.unwrap().unwrap();

    let result = local_result(&streams).await.unwrap().unwrap();
    let root = producer
        .materialize_binding(&result.stream_bindings[0])
        .await
        .unwrap()
        .handle;
    let children = producer.nested_handles(root.stream_id, 0).await.unwrap();
    assert_eq!(children.len(), 1);
    let mut child = producer.catch_up(children[0].clone(), None).await.unwrap();
    for expected in [17, 83] {
        assert_eq!(
            child.next().await.unwrap().unwrap().payload,
            CommittedProducerStreamEventPayload::PackedU8(expected)
        );
    }
    assert_eq!(
        child.next().await.unwrap().unwrap().payload,
        CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Finished)
    );
    assert!(producer.stream_head(&root).await.unwrap().closed);
    assert!(
        StreamAttachmentControl::inspect_attachments(producer.as_ref())
            .await
            .is_empty(),
        "tool result recording must not wait for a caller attachment"
    );
}

#[test]
#[test_r::timeout("30s")]
async fn nested_output_drain_recovers_transport_ids_allocated_by_another_runtime() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let parent = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let session_key = StreamRegistrationInvocation::Local(identity.invocation.idempotency_key);
    let drain = StreamSession::new(producer.clone(), oplog.clone(), session_key.clone(), []);
    let observer = StreamSession::new(producer, oplog, session_key, []);
    let existing = observer
        .ensure_nested_mapping(None, parent.clone(), SessionStreamRole::Output)
        .await
        .unwrap();
    let child_type = SchemaType::u8();
    let element_type = SchemaType::stream(Some(child_type));
    let graph = Arc::new(SchemaGraph::anonymous(element_type.clone()));
    let (publisher, endpoint) = test_output_stream_pair(2).unwrap();
    let (_child_publisher, child_endpoint) = test_output_stream_pair(2).unwrap();
    publisher
        .publish_item(SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
            child_endpoint,
        )))
        .await
        .unwrap();
    publisher.publish_end().await.unwrap();
    let (nested_tx, mut nested_rx) = mpsc::unbounded_channel();
    drain
        .drain_output(
            PendingOwnedStreamDrain {
                activity: None,
                handle: parent,
                endpoint,
                element_type,
                role: SessionStreamRole::Output,
            },
            graph,
            nested_tx,
        )
        .await
        .unwrap();
    let child = nested_rx.try_recv().unwrap();
    drain.recover_session_mappings().await.unwrap();
    observer.recover_session_mappings().await.unwrap();
    assert_eq!(drain.mapping(existing.transport_stream_id), Some(existing));
    let child_mapping = drain.mapping(1).unwrap();
    assert_eq!(child_mapping.handle, child.handle);
    assert_eq!(observer.mapping(1), Some(child_mapping));
}

#[test]
#[test_r::timeout("30s")]
async fn concurrent_nested_mapping_reuses_identity_before_commit_callback_finishes() {
    use crate::durable_host::durable_stream::DurableStreamCommit;
    use std::sync::atomic::AtomicBool;

    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let block = Arc::new(AtomicBool::new(false));
    let reached = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let commit: DurableStreamCommit = Arc::new({
        let oplog = oplog.clone();
        let block = block.clone();
        let reached = reached.clone();
        let release = release.clone();
        move |receipt| {
            let oplog = oplog.clone();
            let block = block.clone();
            let reached = reached.clone();
            let release = release.clone();
            Box::pin(async move {
                oplog.commit(CommitLevel::Always).await.unwrap();
                if let Some(receipt) = receipt {
                    let _ = receipt.send(Ok(()));
                }
                if block.load(Ordering::Acquire) {
                    reached.notify_one();
                    release.acquire().await.unwrap().forget();
                }
            })
        }
    });
    let producer = DurableStreamStore::load_with_commit(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
        commit,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let streams = StreamSession::new(
        producer,
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    block.store(true, Ordering::Release);
    let first = tokio::spawn({
        let streams = streams.clone();
        let handle = handle.clone();
        async move {
            streams
                .ensure_nested_mapping(None, handle, SessionStreamRole::Output)
                .await
        }
    });
    reached.notified().await;
    let mut second = tokio::spawn({
        let streams = streams.clone();
        let handle = handle.clone();
        async move {
            streams
                .ensure_nested_mapping(None, handle, SessionStreamRole::Output)
                .await
        }
    });
    let second_result = tokio::select! {
        result = &mut second => Some(result),
        _ = reached.notified() => None,
    };
    release.add_permits(2);
    let first = first.await.unwrap().unwrap();
    let second = match second_result {
        Some(result) => result,
        None => second.await,
    }
    .unwrap()
    .unwrap();
    assert_eq!(first, second);
    assert_eq!(first.handle, handle);
    assert_eq!(
        streams
            .current_control_metadata()
            .await
            .unwrap()
            .persisted_mapping_count(),
        1
    );
}

fn root_attachment_key(
    identity: &TestIdentity,
    handle: &DurableStreamHandle,
) -> StreamAttachmentKey {
    let mut consumer_invocation = identity.invocation.clone();
    consumer_invocation.callee = crate::test_agent_id("distinct-root-consumer");
    StreamAttachmentKey {
        attachment_id: AttachmentId::primary(
            identity.environment_id,
            &identity.agent_id,
            &identity.invocation.idempotency_key,
        )
        .unwrap(),
        stream_id: handle.stream_id,
        epoch: 1,
        session_key: identity.invocation.clone(),
        producer_environment_id: handle.producer_environment_id,
        producer: handle.producer,
        expected_producer_fingerprint: handle.expected_producer_fingerprint,
        consumer_environment_id: consumer_invocation.callee_environment_id,
        consumer: consumer_invocation.callee,
        expected_consumer_fingerprint: consumer_invocation.callee_fingerprint,
        consumer_invocation,
    }
}

async fn activate_test_root_attachment(
    producer: &DurableStreamStore,
    identity: &TestIdentity,
    handle: &DurableStreamHandle,
) {
    let attachment = root_attachment_key(identity, handle);
    let now = Timestamp::now_utc().to_millis();
    producer
        .prepare_attachment(attachment.clone(), now)
        .await
        .unwrap();
    producer.activate_attachment(attachment, now).await.unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn an_input_drain_of_a_lost_store_leaves_the_rebuilt_source_alone() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let root = SchemaType::stream(Some(SchemaType::u32()));
    let graph = SchemaGraph::anonymous(root.clone());
    let (rebuilt_publisher, rebuilt_endpoint) = test_output_stream_pair(4).unwrap();
    let (_lost_publisher, lost_endpoint) = test_output_stream_pair(4).unwrap();
    let rebuilt = rebuilt_endpoint.lifecycle();
    let lost = lost_endpoint.lifecycle();
    // The drain of the rebuilt Store parks first, so it also registers its source first.
    for endpoint in [rebuilt_endpoint, lost_endpoint] {
        StreamSession::new(
            producer.clone(),
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [],
        )
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())))
        .require_root_attachment_before_production()
        .materialize_agent_input(
            &SchemaValue::Stream(SchemaValueStream::from_host_endpoint(endpoint)),
            &graph,
            &root,
            ComponentRevision::INITIAL,
        )
        .await
        .unwrap();
    }
    let handle = producer
        .handle_for_coordinate(&StreamRegistrationCoordinate::Root {
            invocation_id: identity.invocation.clone(),
            root_kind: StreamRootKind::MethodInput,
            recursive_value_path: Vec::new(),
        })
        .await
        .unwrap()
        .unwrap();

    lost.abort();
    activate_test_root_attachment(&producer, &identity, &handle).await;
    rebuilt_publisher
        .publish_item(SchemaValue::U32(41))
        .await
        .unwrap();
    rebuilt_publisher.publish_end().await.unwrap();

    wait_for_terminal_commit(&producer, handle.stream_id).await;
    let terminal = producer.terminal_event(&handle).await.unwrap().unwrap();
    assert_eq!(
        (terminal.producer_sequence, terminal.payload),
        (
            1,
            CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Finished)
        )
    );
    assert!(
        !rebuilt.source_cancellation().is_cancelled(),
        "the drain of the lost Store cancelled the rebuilt source"
    );
}

/// What the recorded run did with the input before the checkpoint that the replay has to pass.
enum RecordedInput {
    /// The target attached and read an item.
    Read,
    /// As `Read`, in the source that the producer was forked from.
    ReadBeforeFork,
    /// The input ended before a target attached.
    EndedUnread,
}

async fn assert_replayed_input_opens_at_its_recorded_position(recorded: RecordedInput) {
    fn checkpoint(name: &str) -> OplogEntry {
        OplogEntry::RemoveRetryPolicy {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            name: name.to_string(),
            invocation_id: None,
        }
    }
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    oplog.add(checkpoint("first")).await.unwrap();
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: vec![],
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    oplog
        .add(checkpoint("before the target reads"))
        .await
        .unwrap();
    match recorded {
        RecordedInput::Read => {
            activate_test_root_attachment(&producer, &identity, &handle).await;
            producer
                .write_items(
                    None,
                    handle.stream_id,
                    0,
                    StreamItemsPayload::PackedU8(vec![41]),
                )
                .await
                .unwrap();
        }
        RecordedInput::ReadBeforeFork => {
            let StreamRecordReference::Local(LocalStreamId(registration)) = producer
                .local_binding(0, &handle, SessionStreamRole::Input)
                .await
                .unwrap()
                .source
            else {
                panic!("the producer registered the stream");
            };
            let source = crate::test_agent_id("fork-source");
            let source_fingerprint = AgentFingerprint::new();
            let mut key = root_attachment_key(&identity, &handle);
            key.stream_id = StreamId::derive(
                identity.environment_id,
                &source,
                source_fingerprint,
                registration,
            );
            key.producer = source;
            key.expected_producer_fingerprint = source_fingerprint;
            let record =
                StreamSessionRecord::AttachmentActivated(StreamAttachmentActivatedRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    key,
                    activated_at_millis: 0,
                });
            let summary = golem_common::model::oplog::DurableStreamEventSummary::session(&record);
            oplog
                .add(OplogEntry::stream_session(
                    None,
                    OplogPayload::Inline(Box::new(record)),
                    summary,
                    None,
                ))
                .await
                .unwrap();
            producer
                .write_items(
                    None,
                    handle.stream_id,
                    0,
                    StreamItemsPayload::PackedU8(vec![41]),
                )
                .await
                .unwrap();
        }
        RecordedInput::EndedUnread => {
            producer
                .end(
                    None,
                    handle.stream_id,
                    0,
                    StreamTerminalAuthor::Protocol,
                    StreamTerminal::Finished,
                )
                .await
                .unwrap();
        }
    }
    oplog.add(checkpoint("last")).await.unwrap();
    let replay = ReplayState::new_for_owner(
        None,
        OwnedAgentId {
            environment_id: identity.environment_id,
            agent_id: identity.agent_id,
        },
        oplog.clone(),
        golem_common::model::regions::DeletedRegions::default(),
        None,
        crate::durable_host::tool::operation::OwnerToolOperations::new(),
        oplog.current_oplog_index().await,
        None,
        false,
        crate::durable_host::replay_state::ReplayOverlap::SERIAL,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    )
    .with_replay_state(replay.clone())
    .require_root_attachment_before_production();
    let mut admission =
        tokio::spawn(async move { streams.wait_for_input_admission(&handle).await });

    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut admission)
            .await
            .is_err(),
        "the input opened before the replay reached its record"
    );
    replay.get_oplog_entry(None).await.unwrap();
    assert!(
        replay.has_replay_remaining(),
        "the replay reached its end, which opens every input"
    );
    tokio::time::timeout(Duration::from_secs(5), admission)
        .await
        .expect("the input stayed closed after the replay passed its record")
        .unwrap()
        .unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn a_replayed_input_takes_no_item_before_the_recorded_attachment() {
    assert_replayed_input_opens_at_its_recorded_position(RecordedInput::Read).await;
}

#[test]
#[test_r::timeout("30s")]
async fn a_replayed_input_of_a_fork_takes_no_item_before_the_attachment_of_its_source() {
    assert_replayed_input_opens_at_its_recorded_position(RecordedInput::ReadBeforeFork).await;
}

#[test]
#[test_r::timeout("30s")]
async fn a_replayed_input_that_ended_unread_refuses_no_write_before_its_terminal() {
    assert_replayed_input_opens_at_its_recorded_position(RecordedInput::EndedUnread).await;
}

async fn assert_local_nested_stream_drains_after_root_admission(root_kind: StreamRootKind) {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    )
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog)))
    .require_root_attachment_before_production();
    let child_type = SchemaType::stream(Some(SchemaType::u8()));
    let root_type = SchemaType::stream(Some(child_type));
    let graph = SchemaGraph::anonymous(root_type.clone());
    let (root_publisher, root_endpoint) = test_output_stream_pair(4).unwrap();

    let materialize_result = match root_kind {
        StreamRootKind::MethodInput => {
            streams
                .materialize_agent_input(
                    &SchemaValue::Stream(SchemaValueStream::from_host_endpoint(root_endpoint)),
                    &graph,
                    &root_type,
                    ComponentRevision::INITIAL,
                )
                .await
                .unwrap();
            None
        }
        StreamRootKind::MethodResult => {
            let streams = streams.clone();
            let graph = graph.clone();
            let root_type = root_type.clone();
            Some(tokio::spawn(async move {
                streams
                    .materialize_result(
                        SchemaValue::Stream(SchemaValueStream::from_host_endpoint(root_endpoint)),
                        &graph,
                        &root_type,
                        ComponentRevision::INITIAL,
                    )
                    .await
            }))
        }
    };
    let coordinate = StreamRegistrationCoordinate::Root {
        invocation_id: identity.invocation.clone(),
        root_kind,
        recursive_value_path: Vec::new(),
    };
    let root_handle = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Some(handle) = producer.handle_for_coordinate(&coordinate).await.unwrap() {
                break handle;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("root stream was not registered");
    assert_eq!(
        producer
            .input_high_water(root_handle.stream_id)
            .await
            .unwrap(),
        None
    );

    activate_test_root_attachment(&producer, &identity, &root_handle).await;
    let (first_publisher, first_endpoint) = test_output_stream_pair(2).unwrap();
    let (second_publisher, second_endpoint) = test_output_stream_pair(2).unwrap();
    root_publisher
        .publish_item(SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
            first_endpoint,
        )))
        .await
        .unwrap();
    root_publisher
        .publish_item(SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
            second_endpoint,
        )))
        .await
        .unwrap();
    root_publisher.publish_end().await.unwrap();
    wait_for_terminal_commit(&producer, root_handle.stream_id).await;

    // Both children are queued before the parent's final join, but remain live afterwards.
    let first_handle = producer
        .nested_handles(root_handle.stream_id, 0)
        .await
        .unwrap()[0]
        .clone();
    let second_handle = producer
        .nested_handles(root_handle.stream_id, 1)
        .await
        .unwrap()[0]
        .clone();
    first_publisher
        .publish_item(SchemaValue::U8(17))
        .await
        .unwrap();
    first_publisher.publish_end().await.unwrap();
    second_publisher
        .publish_item(SchemaValue::U8(29))
        .await
        .unwrap();
    second_publisher.publish_end().await.unwrap();

    for (handle, expected) in [(first_handle, 17), (second_handle, 29)] {
        let mut reader = DurableStreamReader::Owned {
            source_wait_wake: producer.source_wait_wake(&handle).await.unwrap(),
            reader: Box::new(producer.catch_up(handle.clone(), None).await.unwrap()),
            source: producer.clone(),
            handle: Box::new(handle),
            foreign_binding: false,
            next_journal_lag_sample: Instant::now(),
        };
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), reader.next()).await.unwrap().unwrap().unwrap().payload,
            CommittedProducerStreamEventPayload::PackedU8(value) if value == expected
        ));
        assert!(matches!(
            reader.next().await.unwrap().unwrap().payload,
            CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Finished)
        ));
    }
    assert_eq!(
        StreamAttachmentControl::inspect_attachments(producer.as_ref())
            .await
            .len(),
        1,
        "local nested streams must not require independent attachments"
    );
    if let Some(task) = materialize_result {
        task.await.unwrap().unwrap();
    }
}

#[test]
async fn caller_input_local_nested_streams_inherit_root_admission() {
    assert_local_nested_stream_drains_after_root_admission(StreamRootKind::MethodInput).await;
}

#[test]
async fn result_local_nested_streams_inherit_root_admission() {
    assert_local_nested_stream_drains_after_root_admission(StreamRootKind::MethodResult).await;
}

struct RecordingConsumerJournal {
    oplog: Arc<dyn Oplog>,
    commits: Arc<AtomicU64>,
}

type LagSample = (Option<StreamOffset>, Result<usize, ()>);

struct LagRecordingSource {
    producer: Arc<DurableStreamStore>,
    calls: Mutex<Vec<LagSample>>,
    failures_remaining: AtomicU64,
}

impl LagRecordingSource {
    fn new(producer: Arc<DurableStreamStore>, failures: u64) -> Arc<Self> {
        Arc::new(Self {
            producer,
            calls: Mutex::new(Vec::new()),
            failures_remaining: AtomicU64::new(failures),
        })
    }
}

#[async_trait::async_trait]
#[golem_async_trait::region_simple]
impl AttachedStreamSegmentSource for LagRecordingSource {
    async fn journal_lag_events(
        &self,
        handle: &DurableStreamHandle,
        after: Option<StreamOffset>,
    ) -> Result<usize, StreamStoreError> {
        if self
            .failures_remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            self.calls.lock().await.push((after, Err(())));
            return Err(StreamStoreError::InvalidHandle);
        }
        let lag = self.producer.journal_lag_events(handle, after).await?;
        self.calls.lock().await.push((after, Ok(lag)));
        Ok(lag)
    }

    async fn read_attached_segment(
        &self,
        attachment: &StreamAttachmentKey,
        handle: &DurableStreamHandle,
        now_millis: u64,
        after: Option<StreamOffset>,
        through: Option<StreamOffset>,
    ) -> Result<Vec<CommittedProducerStreamEvent>, StreamStoreError> {
        self.producer
            .read_attached_segment(attachment, handle, now_millis, after, through)
            .await
    }

    async fn wait_for_attached_segment(
        &self,
        attachment: &StreamAttachmentKey,
        handle: &DurableStreamHandle,
        now_millis: u64,
        after: Option<StreamOffset>,
    ) -> Result<Vec<CommittedProducerStreamEvent>, StreamStoreError> {
        self.producer
            .wait_for_attached_segment(attachment, handle, now_millis, after)
            .await
    }
}

struct AttachedProducerRpc {
    producer: Arc<DurableStreamStore>,
    cancellation_owner: Option<Arc<DurableStreamStore>>,
    stall_next_cancel: std::sync::atomic::AtomicBool,
    scripted_reads: Mutex<VecDeque<Result<Vec<u8>, DurableStreamRemoteError<RpcError>>>>,
    pending_read: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    read_requests:
        Mutex<Vec<golem_common::base_model::durable_stream::AttachedStreamSegmentRequest>>,
}

#[async_trait::async_trait]
#[golem_async_trait::region_simple]
impl Rpc for AttachedProducerRpc {
    async fn wake_waiter(
        &self,
        _waiter: &crate::services::rpc_waiters::RpcWaiter,
    ) -> Result<(), golem_service_base::error::worker_executor::WorkerExecutorError> {
        Ok(())
    }

    async fn relay_awaited_rpc(
        &self,
        _: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result,
        WorkerExecutorError,
    > {
        unreachable!("test RPC only serves attached stream segments")
    }

    async fn invocation_handle(
        &self,
        _invocation_id: &golem_common::model::OwnedInvocationId,
        _caller: &golem_common::model::caller::Caller,
        _ancestors: &golem_common::base_model::InvocationAncestors,
        _operation: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation,
        _auth: &AuthCtx,
        _known_contracts: &[[u8; 32]],
    ) -> Result<
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess,
        WorkerExecutorError,
    > {
        unreachable!("test RPC only serves attached stream segments")
    }

    async fn create_and_initialize(
        &self,
        _target: ResolvedTarget,
        _exclusive: bool,
        _self_created_by: AccountId,
        _self_agent_id: &AgentId,
        _self_env: &[(String, String)],
        _self_stack: golem_common::model::invocation_context::InvocationContextStack,
        _caller: &golem_common::model::caller::Caller,
        _ancestors: &golem_common::base_model::InvocationAncestors,
        _config: Vec<AgentConfigEntryDto>,
        _auth_ctx: &AuthCtx,
        _idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, WorkerExecutorError> {
        unreachable!("test RPC only serves attached stream segments")
    }

    async fn schedule_invocation(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _expected_fingerprint: AgentFingerprint,
        _request_key: golem_common::model::InvocationRequestKey,
        _invocation: golem_common::model::AgentInvocation,
        _scheduled_at: jiff::Timestamp,
        _self_agent_id: &golem_common::model::AgentId,
        _auth_ctx: &AuthCtx,
    ) -> Result<(), RpcError> {
        Err(RpcError::ProtocolError {
            details: "scheduling is not supported by this test RPC".to_string(),
        })
    }

    async fn control_durable_stream_attachment(
        &self,
        request: golem_common::base_model::durable_stream::StreamAttachmentControlRequest,
        _auth_ctx: &AuthCtx,
    ) -> Result<bool, DurableStreamRemoteError<RpcError>> {
        if self.stall_next_cancel.swap(false, Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.cancellation_owner.is_none() {
            use golem_common::base_model::durable_stream::StreamAttachmentControlOperation;
            return match request.operation {
                StreamAttachmentControlOperation::Prepare { key, now_millis } => self
                    .producer
                    .prepare_attachment(key, now_millis)
                    .await
                    .map(|outcome| outcome.replayed),
                StreamAttachmentControlOperation::Activate { key, now_millis } => self
                    .producer
                    .activate_attachment(key, now_millis)
                    .await
                    .map(|outcome| outcome.replayed),
                StreamAttachmentControlOperation::Cancel { key, cancellation } => self
                    .producer
                    .cancel_open(
                        None,
                        key.stream_id,
                        cancellation.authored_by,
                        cancellation.terminal,
                    )
                    .await
                    .map(|_| false),
                _ => panic!("unexpected control RPC"),
            }
            .map_err(|error| {
                DurableStreamRemoteError::Other(RpcError::ProtocolError {
                    details: error.to_string(),
                })
            });
        }
        let owner = self.cancellation_owner.as_ref().unwrap();
        assert!(matches!(
            request.operation,
            golem_common::base_model::durable_stream::StreamAttachmentControlOperation::Cancel {
                cancellation: StreamCancellationRequest {
                    direction: SessionStreamRole::Input,
                    side: StreamEndpointSide::Consumer,
                    terminal: StreamTerminal::ConsumerCancelled { .. },
                    ..
                },
                ..
            } | golem_common::base_model::durable_stream::StreamAttachmentControlOperation::Prepare { .. }
        ));
        owner.poison();
        owner.wait_durable_drained().await;
        Ok(true)
    }

    async fn create_demand(
        &self,
        _target: ResolvedTarget,
        _method_name: &str,
        _invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
        _self_created_by: AccountId,
        _self_agent_id: &AgentId,
        _self_env: &[(String, String)],
        _self_stack: golem_common::model::invocation_context::InvocationContextStack,
        _caller: &golem_common::model::caller::Caller,
        _ancestors: &golem_common::base_model::InvocationAncestors,
        _config: Vec<AgentConfigEntryDto>,
        _auth_ctx: &AuthCtx,
        _idempotency_key: Option<IdempotencyKey>,
        _freshness_disposition: InvocationFreshnessDisposition,
    ) -> Result<Box<dyn RpcDemand>, RpcError> {
        unreachable!("test RPC only serves attached stream segments")
    }

    async fn invoke_and_await(
        &self,
        _target: ResolvedTarget,
        _idempotency_key: Option<IdempotencyKey>,
        _freshness_disposition: InvocationFreshnessDisposition,
        _expected_callee_fingerprint: Option<golem_common::model::AgentFingerprint>,
        _method_name: String,
        _method_parameters: SchemaValue,
        _self_created_by: AccountId,
        _self_agent_id: &AgentId,
        _self_env: &[(String, String)],
        _self_stack: golem_common::model::invocation_context::InvocationContextStack,
        _caller: &golem_common::model::caller::Caller,
        _ancestors: &golem_common::base_model::InvocationAncestors,
        _config: Vec<AgentConfigEntryDto>,
        _auth_ctx: &AuthCtx,
        _scope_card: Option<golem_common::base_model::card::ScopeCard>,
        _awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<SchemaValue, RpcError> {
        unreachable!("test RPC only serves attached stream segments")
    }

    async fn read_durable_stream_segment(
        &self,
        request: golem_common::base_model::durable_stream::DurableStreamReadRequest,
        _auth_ctx: &AuthCtx,
    ) -> Result<Vec<u8>, DurableStreamRemoteError<RpcError>> {
        let golem_common::base_model::durable_stream::DurableStreamReadRequest::AttachedConsumer(
            request,
        ) = request
        else {
            unreachable!("test RPC only serves attached stream segments")
        };
        self.read_requests.lock().await.push(*request.clone());
        if let Some(pending) = self.pending_read.lock().await.take() {
            pending.await.unwrap();
        }
        if let Some(response) = self.scripted_reads.lock().await.pop_front() {
            return response;
        }
        let events = if request.wait_for_events {
            self.producer
                .wait_for_attached_segment(
                    &request.attachment,
                    &request.mapping.handle,
                    113,
                    request.after,
                )
                .await
        } else {
            self.producer
                .read_attached_segment(
                    &request.attachment,
                    &request.mapping.handle,
                    113,
                    request.after,
                    request.through,
                )
                .await
        }
        .map_err(|error| {
            DurableStreamRemoteError::from_producer(error, |details| RpcError::ProtocolError {
                details,
            })
        })?;
        golem_common::serialization::serialize(&events)
            .map_err(|error| RpcError::ProtocolError {
                details: error.to_string(),
            })
            .map_err(Into::into)
    }

    async fn invoke(
        &self,
        _target: ResolvedTarget,
        _idempotency_key: Option<IdempotencyKey>,
        _freshness_disposition: InvocationFreshnessDisposition,
        _expected_callee_fingerprint: Option<golem_common::model::AgentFingerprint>,
        _method_name: String,
        _method_parameters: SchemaValue,
        _self_created_by: AccountId,
        _self_agent_id: &AgentId,
        _self_env: &[(String, String)],
        _self_stack: golem_common::model::invocation_context::InvocationContextStack,
        _caller: &golem_common::model::caller::Caller,
        _ancestors: &golem_common::base_model::InvocationAncestors,
        _config: Vec<AgentConfigEntryDto>,
        _auth_ctx: &AuthCtx,
    ) -> Result<(), RpcError> {
        unreachable!("test RPC only serves attached stream segments")
    }
}

#[test]
#[test_r::timeout("10s")]
async fn routed_attached_reads_retry_only_unavailable_without_changing_the_cursor() {
    let identity = identity();
    let producer = DurableStreamStore::load(
        Arc::new(TestOplog::default()),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let attachment = attachment_key(&identity, handle.stream_id);
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 17,
        handle: handle.clone(),
        role: SessionStreamRole::Input,
    };
    let rpc = Arc::new(AttachedProducerRpc {
        producer: producer.clone(),
        cancellation_owner: None,
        stall_next_cancel: Default::default(),
        scripted_reads: Mutex::default(),
        pending_read: Mutex::default(),
        read_requests: Mutex::default(),
    });
    let source = RoutedAttachedStreamSegmentSource::new(
        rpc.clone(),
        mapping.clone(),
        Arc::new(AuthCtx::System),
        producer,
    );
    let after = Some(StreamOffset::new(OplogIndex::from_u64(41), 3));
    let through = Some(StreamOffset::new(OplogIndex::from_u64(59), 7));
    let expected = vec![CommittedProducerStreamEvent {
        stream_id: handle.stream_id,
        producer_sequence: 11,
        offset: StreamOffset::new(OplogIndex::from_u64(43), 4),
        packed_u8_batch_end: None,
        terminal_author: None,
        terminal_origin: None,
        nested_handles: Vec::new(),
        nested_references: Vec::new(),
        payload: CommittedProducerStreamEventPayload::PackedU8(37),
    }];
    for wait_for_events in [false, true] {
        let read = || async {
            if wait_for_events {
                source
                    .wait_for_attached_segment(&attachment, &handle, 113, after)
                    .await
            } else {
                source
                    .read_attached_segment(&attachment, &handle, 113, after, through)
                    .await
            }
        };
        rpc.scripted_reads.lock().await.extend([
            Err(DurableStreamRemoteError::Unavailable),
            Err(DurableStreamRemoteError::Unavailable),
            Ok(golem_common::serialization::serialize(&expected).unwrap()),
        ]);
        assert_eq!(read().await.unwrap(), expected);
        let requests = std::mem::take(&mut *rpc.read_requests.lock().await);
        assert_eq!(requests.len(), 3);
        for request in requests {
            assert_eq!(request.attachment, attachment);
            assert_eq!(request.mapping, mapping);
            assert_eq!(request.after, after);
            assert_eq!(
                request.through,
                if wait_for_events { None } else { through }
            );
            assert_eq!(request.wait_for_events, wait_for_events);
        }

        rpc.scripted_reads
            .lock()
            .await
            .push_back(Err(DurableStreamRemoteError::Other(RpcError::Denied {
                details: "access revoked".to_string(),
            })));
        assert!(
            matches!(read().await, Err(StreamStoreError::Oplog(message)) if message.contains("access revoked"))
        );
        assert_eq!(rpc.read_requests.lock().await.len(), 1);
        rpc.read_requests.lock().await.clear();

        rpc.scripted_reads
            .lock()
            .await
            .push_back(Err(DurableStreamRemoteError::Unavailable));
        let mut pending = Box::pin(read());
        assert!(futures::poll!(pending.as_mut()).is_pending());
        assert_eq!(rpc.read_requests.lock().await.len(), 1);
        drop(pending);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(rpc.read_requests.lock().await.len(), 1);
        rpc.read_requests.lock().await.clear();

        let (sender, receiver) = tokio::sync::oneshot::channel();
        *rpc.pending_read.lock().await = Some(receiver);
        let mut pending = Box::pin(read());
        assert!(futures::poll!(pending.as_mut()).is_pending());
        assert!(!sender.is_closed());
        assert_eq!(rpc.read_requests.lock().await.len(), 1);
        drop(pending);
        assert!(sender.is_closed());
        rpc.read_requests.lock().await.clear();
    }
}

fn union_with_stream_in_second_branch() -> SchemaType {
    let field = |name: &str, body| NamedFieldType {
        name: name.to_string(),
        body,
        metadata: Default::default(),
    };
    SchemaType::union(UnionSpec {
        branches: vec![
            UnionBranch {
                tag: "plain".to_string(),
                body: SchemaType::record(vec![field("kind", SchemaType::string())]),
                discriminator: DiscriminatorRule::FieldEquals(FieldDiscriminator {
                    field_name: "kind".to_string(),
                    literal: Some("plain".to_string()),
                }),
                metadata: Default::default(),
            },
            UnionBranch {
                tag: "stream".to_string(),
                body: SchemaType::record(vec![
                    field("kind", SchemaType::string()),
                    field("values", SchemaType::stream(Some(SchemaType::u32()))),
                ]),
                discriminator: DiscriminatorRule::FieldEquals(FieldDiscriminator {
                    field_name: "kind".to_string(),
                    literal: Some("stream".to_string()),
                }),
                metadata: Default::default(),
            },
        ],
    })
}

fn stream_union_value(stream: SchemaValueStream) -> SchemaValue {
    SchemaValue::Union(UnionValuePayload {
        tag: "stream".to_string(),
        body: Box::new(SchemaValue::Record {
            fields: vec![
                SchemaValue::String("stream".to_string()),
                SchemaValue::Stream(stream),
            ],
        }),
    })
}

#[test]
fn late_input_is_discarded_after_the_session_or_consumer_terminates() {
    let session_key = identity().invocation;
    let fence = |terminal| {
        StreamStoreError::FencedByTerminal(Box::new(CommittedProducerStreamEvent {
            stream_id: StreamId(Uuid::from_u128(1)),
            producer_sequence: 0,
            offset: StreamOffset::new(OplogIndex::INITIAL, 0),
            packed_u8_batch_end: None,
            terminal_author: Some(StreamTerminalAuthor::Guest),
            terminal_origin: Some(StreamTerminalOrigin::Control),
            nested_handles: Vec::new(),
            nested_references: Vec::new(),
            payload: CommittedProducerStreamEventPayload::Terminal(terminal),
        }))
    };
    assert!(discards_input_after_terminal(
        &StreamStoreError::SessionFinished(session_key.clone()),
        &session_key,
    ));
    assert!(discards_input_after_terminal(
        &StreamStoreError::ClosedByOtherProducer,
        &session_key,
    ));
    assert!(discards_input_after_terminal(
        &fence(StreamTerminal::ConsumerCancelled { details: None }),
        &session_key,
    ));
    assert!(!discards_input_after_terminal(
        &fence(StreamTerminal::Finished),
        &session_key,
    ));
}

pub(super) async fn backpressured_session_input() -> (
    Arc<DurableStreamStore>,
    StreamSession,
    DurableCatchUpReader,
    DurableStreamHandle,
) {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        Some(1),
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let attachment_id = AttachmentId::primary(
        identity.environment_id,
        &identity.agent_id,
        &identity.invocation.idempotency_key,
    )
    .unwrap();
    let attempt_id = AttemptId::fresh();
    let pending_invocation_oplog_index = append_prepared_pending(
        producer.as_ref(),
        oplog.as_ref(),
        &identity,
        attachment_id,
        attempt_id,
        &handle,
        SessionStreamRole::Input,
    )
    .await;
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Attached(StreamSessionAttachedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: identity.invocation.idempotency_key,
                acceptance: oplog.session_acceptance(&identity.invocation.idempotency_key),
                attachment_id,
                attempt_id,
                epoch: 1,
                pending_invocation_oplog_index,
            }),
        )
        .await
        .unwrap();
    let streams = open_local_session(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [StreamSessionMappingRecord {
            transport_stream_id: 7,
            handle: handle.clone(),
            role: SessionStreamRole::Input,
        }],
    )
    .await
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog)));
    let reader = producer.catch_up(handle.clone(), None).await.unwrap();
    producer
        .write_items(
            None,
            handle.stream_id,
            0,
            StreamItemsPayload::PackedU8(vec![1]),
        )
        .await
        .unwrap();
    (producer, streams, reader, handle)
}

async fn wait_for_terminal_commit(producer: &DurableStreamStore, stream_id: StreamId) {
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if producer
                .input_high_water(stream_id)
                .await
                .unwrap()
                .is_some_and(|high_water| high_water.terminal)
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("stream terminal was not committed");
}

#[test]
#[test_r::timeout("30s")]
async fn byte_output_replay_checks_bytes_and_terminal_without_rewriting_history() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    // Persist differently sized batches before discarding all resident stream state.
    producer
        .write_items(
            None,
            handle.stream_id,
            0,
            StreamItemsPayload::PackedU8(vec![0, 255]),
        )
        .await
        .unwrap();
    producer
        .write_items(
            None,
            handle.stream_id,
            2,
            StreamItemsPayload::PackedU8(vec![9]),
        )
        .await
        .unwrap();
    drop(producer);
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [StreamSessionMappingRecord {
            transport_stream_id: 7,
            handle: handle.clone(),
            role: SessionStreamRole::Output,
        }],
    );
    let (publisher, endpoint) = test_output_stream_pair(2).unwrap();
    let ((), result) = tokio::join!(
        async {
            for byte in [0, 255, 9, 128] {
                publisher.publish_item(SchemaValue::U8(byte)).await.unwrap();
            }
            publisher.publish_end().await.unwrap();
        },
        streams.drain_registered_output(
            handle.clone(),
            endpoint,
            Arc::new(SchemaGraph::empty()),
            SchemaType::u8()
        )
    );
    result.unwrap();
    let mut reader = producer.catch_up(handle.clone(), None).await.unwrap();
    for (sequence, byte) in [0, 255, 9, 128].into_iter().enumerate() {
        let event = reader.next().await.unwrap().unwrap();
        assert_eq!(event.producer_sequence, sequence as u64);
        assert_eq!(
            event.payload,
            CommittedProducerStreamEventPayload::PackedU8(byte)
        );
    }
    let terminal = reader.next().await.unwrap().unwrap();
    assert_eq!(terminal.producer_sequence, 4);
    assert_eq!(
        terminal.payload,
        CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Finished)
    );
    assert!(reader.next().await.unwrap().is_none());
    let completed_index = oplog.current_oplog_index().await;

    for (bytes, terminal_error, terminal_origin, should_succeed) in [
        (
            vec![0, 255, 9, 128],
            None,
            StreamTerminalOrigin::Source,
            true,
        ),
        (
            vec![0, 254, 9, 128],
            None,
            StreamTerminalOrigin::Source,
            false,
        ),
        (vec![0, 255], None, StreamTerminalOrigin::Source, false),
        (
            vec![0, 255, 9, 128, 17],
            None,
            StreamTerminalOrigin::Source,
            false,
        ),
        (
            vec![0, 255, 9, 128],
            Some("different terminal"),
            StreamTerminalOrigin::Source,
            false,
        ),
        (
            vec![0, 255, 9, 128],
            None,
            StreamTerminalOrigin::Control,
            false,
        ),
    ] {
        let (publisher, endpoint) = test_output_stream_pair(8).unwrap();
        let ((), result) = tokio::join!(
            async {
                for byte in bytes {
                    let _ = publisher.publish_item(SchemaValue::U8(byte)).await;
                }
                if let Some(error) = terminal_error {
                    let _ = publisher.publish_error(error.to_string()).await;
                } else {
                    let _ = publisher
                        .publish_terminal_with_origin(
                            StreamTerminalAuthor::Guest,
                            terminal_origin,
                            StreamTerminal::Finished,
                        )
                        .await;
                }
            },
            streams.drain_registered_output(
                handle.clone(),
                endpoint,
                Arc::new(SchemaGraph::empty()),
                SchemaType::u8()
            )
        );
        assert_eq!(result.is_ok(), should_succeed, "{result:?}");
        assert_eq!(oplog.current_oplog_index().await, completed_index);
    }
}

#[test]
#[test_r::timeout("30s")]
async fn output_reconstruction_distinguishes_source_and_control_terminals() {
    for bytes in [false, true] {
        for prefix_len in [0, 3] {
            for origin in [StreamTerminalOrigin::Source, StreamTerminalOrigin::Control] {
                let identity = identity();
                let oplog = Arc::new(TestOplog::default());
                let producer = DurableStreamStore::load(
                    oplog.clone(),
                    identity.environment_id,
                    identity.agent_id,
                    identity.fingerprint,
                    None,
                )
                .await
                .unwrap();
                let handle = producer
                    .register(
                        None,
                        registration(
                            &identity,
                            StreamRegistrationCoordinate::Root {
                                invocation_id: identity.invocation.clone(),
                                root_kind: StreamRootKind::MethodResult,
                                recursive_value_path: vec![],
                            },
                            StreamSourceKind::InvocationOutput,
                        ),
                    )
                    .await
                    .unwrap()
                    .value;
                let values = [13u8, 41, 7];
                for (sequence, value) in values[..prefix_len].iter().copied().enumerate() {
                    let payload = if bytes {
                        StreamItemsPayload::PackedU8(vec![value])
                    } else {
                        StreamItemsPayload::Values(vec![
                            ProtoSchemaValue::try_from(SchemaValue::U32(u32::from(value)))
                                .unwrap()
                                .encode_to_vec(),
                        ])
                    };
                    producer
                        .write_items(None, handle.stream_id, sequence as u64, payload)
                        .await
                        .unwrap();
                }
                let terminal =
                    StreamTerminal::Failed(StreamError::Interrupted("upstream stopped".into()));
                match origin {
                    StreamTerminalOrigin::Source => {
                        producer
                            .end(
                                None,
                                handle.stream_id,
                                prefix_len as u64,
                                StreamTerminalAuthor::Host,
                                terminal.clone(),
                            )
                            .await
                            .unwrap();
                    }
                    StreamTerminalOrigin::Control => {
                        producer
                            .cancel_open(
                                None,
                                handle.stream_id,
                                StreamTerminalAuthor::Host,
                                terminal.clone(),
                            )
                            .await
                            .unwrap();
                    }
                }
                drop(producer);
                let producer = DurableStreamStore::load(
                    oplog.clone(),
                    identity.environment_id,
                    identity.agent_id,
                    identity.fingerprint,
                    None,
                )
                .await
                .unwrap();
                let selected = producer.terminal_event(&handle).await.unwrap().unwrap();
                assert_eq!(selected.terminal_origin, Some(origin));
                assert_eq!(selected.terminal_author, Some(StreamTerminalAuthor::Host));
                assert_eq!(
                    selected.payload,
                    CommittedProducerStreamEventPayload::Terminal(terminal)
                );
                let streams = StreamSession::new(
                    producer,
                    oplog.clone(),
                    StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
                    [],
                );
                let before = oplog.current_oplog_index().await;
                for replay in [
                    "same",
                    "changed",
                    "truncated",
                    "different-terminal",
                    "missing-terminal",
                    "extra-item",
                    "preflight-error",
                    "encoding-error",
                ] {
                    if prefix_len == 0 && matches!(replay, "changed" | "truncated") {
                        continue;
                    }
                    let (publisher, endpoint) = test_output_stream_pair(8).unwrap();
                    let count = if replay == "truncated" {
                        prefix_len - 1
                    } else {
                        prefix_len
                    };
                    for (index, value) in values[..count].iter().copied().enumerate() {
                        let value = if replay == "changed" && index == 1 {
                            42
                        } else {
                            value
                        };
                        publisher
                            .publish_item(if bytes {
                                SchemaValue::U8(value)
                            } else {
                                SchemaValue::U32(u32::from(value))
                            })
                            .await
                            .unwrap();
                    }
                    if origin == StreamTerminalOrigin::Source {
                        if replay == "extra-item" {
                            publisher
                                .publish_item(if bytes {
                                    SchemaValue::U8(99)
                                } else {
                                    SchemaValue::U32(99)
                                })
                                .await
                                .unwrap();
                        } else if replay == "preflight-error" {
                            let mut value = SchemaValue::U32(13);
                            for _ in 0..=MAX_STREAM_VALUE_TRAVERSAL_DEPTH {
                                value = SchemaValue::Option {
                                    inner: Some(Box::new(value)),
                                };
                            }
                            publisher.publish_item(value).await.unwrap();
                        } else if replay == "encoding-error" {
                            publisher
                                .publish_item(SchemaValue::Stream(
                                    SchemaValueStream::from_host_endpoint(()),
                                ))
                                .await
                                .unwrap();
                        } else if replay == "missing-terminal" {
                            publisher.close_without_terminal();
                        } else {
                            let message = if replay == "different-terminal" {
                                "changed failure"
                            } else {
                                "upstream stopped"
                            };
                            publisher
                                .publish_host_error(
                                    anyhow::Error::new(ClassifiedHostError {
                                        kind: HostFailureKind::Permanent,
                                        message: message.into(),
                                    }),
                                    "must retain classified error".into(),
                                )
                                .await
                                .unwrap();
                        }
                    } else if replay == "truncated" {
                        publisher.publish_end().await.unwrap();
                    }
                    // A control-selected terminal must finish even while this source stays open.
                    let result = streams
                        .drain_registered_output(
                            handle.clone(),
                            endpoint,
                            Arc::new(SchemaGraph::empty()),
                            if bytes {
                                SchemaType::u8()
                            } else {
                                SchemaType::u32()
                            },
                        )
                        .await;
                    let expected = replay == "same"
                        || (origin == StreamTerminalOrigin::Control
                            && matches!(
                                replay,
                                "different-terminal"
                                    | "missing-terminal"
                                    | "extra-item"
                                    | "preflight-error"
                                    | "encoding-error"
                            ));
                    assert_eq!(
                        result.is_ok(),
                        expected,
                        "bytes={bytes}, prefix={prefix_len}, origin={origin:?}, replay={replay}: {result:?}"
                    );
                    assert_eq!(oplog.current_oplog_index().await, before);
                    drop(publisher);
                }
            }
        }
    }
}

#[test]
#[test_r::timeout("10s")]
async fn scalar_source_failures_reproduce_their_recorded_terminal() {
    let failure_value = |kind| {
        if kind == "preflight" {
            let mut value = SchemaValue::U32(13);
            for _ in 0..=MAX_STREAM_VALUE_TRAVERSAL_DEPTH {
                value = SchemaValue::Option {
                    inner: Some(Box::new(value)),
                };
            }
            value
        } else {
            SchemaValue::Stream(SchemaValueStream::from_host_endpoint(()))
        }
    };
    for failure in ["closed", "preflight", "encoding"] {
        let identity = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let handle = producer
            .register(
                None,
                registration(
                    &identity,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: identity.invocation.clone(),
                        root_kind: StreamRootKind::MethodResult,
                        recursive_value_path: vec![],
                    },
                    StreamSourceKind::InvocationOutput,
                ),
            )
            .await
            .unwrap()
            .value;
        let streams = StreamSession::new(
            producer.clone(),
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [],
        );
        let (publisher, endpoint) = test_output_stream_pair(8).unwrap();
        publisher.publish_item(SchemaValue::U32(13)).await.unwrap();
        if failure == "closed" {
            publisher.close_without_terminal();
        } else {
            publisher
                .publish_item(failure_value(failure))
                .await
                .unwrap();
        }
        streams
            .drain_registered_output(
                handle.clone(),
                endpoint,
                Arc::new(SchemaGraph::empty()),
                SchemaType::u32(),
            )
            .await
            .unwrap();
        let recorded = producer.terminal_event(&handle).await.unwrap().unwrap();
        assert_eq!(recorded.producer_sequence, 1);
        assert_eq!(recorded.terminal_origin, Some(StreamTerminalOrigin::Source));
        assert_eq!(
            recorded.terminal_author,
            Some(if failure == "closed" {
                StreamTerminalAuthor::Host
            } else {
                StreamTerminalAuthor::Protocol
            })
        );
        assert!(matches!(&recorded.payload,
            CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Failed(StreamError::Interrupted(message))) if !message.is_empty()));
        drop(streams);
        drop(producer);
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let streams = StreamSession::new(
            producer.clone(),
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [],
        );
        let before = oplog.current_oplog_index().await;
        for replay in ["same", "different", "item", "end"] {
            let (publisher, endpoint) = test_output_stream_pair(8).unwrap();
            publisher.publish_item(SchemaValue::U32(13)).await.unwrap();
            match replay {
                "same" if failure == "closed" => publisher.close_without_terminal(),
                "same" => {
                    publisher
                        .publish_item(failure_value(failure))
                        .await
                        .unwrap();
                }
                "different" => {
                    publisher
                        .publish_host_error(
                            anyhow::Error::new(ClassifiedHostError {
                                kind: HostFailureKind::Permanent,
                                message: "different source failure".into(),
                            }),
                            "classified failure".into(),
                        )
                        .await
                        .unwrap();
                }
                "item" => {
                    publisher.publish_item(SchemaValue::U32(41)).await.unwrap();
                }
                "end" => {
                    publisher.publish_end().await.unwrap();
                }
                _ => unreachable!(),
            }
            let result = streams
                .drain_registered_output(
                    handle.clone(),
                    endpoint,
                    Arc::new(SchemaGraph::empty()),
                    SchemaType::u32(),
                )
                .await;
            assert_eq!(
                result.is_ok(),
                replay == "same",
                "failure={failure}, replay={replay}: {result:?}"
            );
            assert_eq!(
                producer.terminal_event(&handle).await.unwrap(),
                Some(recorded.clone())
            );
            assert_eq!(oplog.current_oplog_index().await, before);
        }
    }
}

#[test]
#[test_r::timeout("10s")]
async fn bug_finder_byte_control_terminal_during_batch_is_successful_stop() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: vec![],
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let streams = StreamSession::new(
        producer.clone(),
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    let (publisher, endpoint) = test_output_stream_pair(8).unwrap();
    publisher.publish_item(SchemaValue::U8(13)).await.unwrap();
    let (nested_tx, _nested_rx) = mpsc::unbounded_channel();
    let mut drain = Box::pin(streams.drain_output(
        PendingOwnedStreamDrain {
            activity: None,
            handle: handle.clone(),
            endpoint,
            element_type: SchemaType::u8(),
            role: SessionStreamRole::Output,
        },
        Arc::new(SchemaGraph::anonymous(SchemaType::u8())),
        nested_tx,
    ));
    // Poll through the queued byte into the 50 ms batch wait, without spawning the drain.
    assert!(futures::poll!(drain.as_mut()).is_pending());
    producer
        .cancel_open(
            None,
            handle.stream_id,
            StreamTerminalAuthor::Host,
            StreamTerminal::Failed(StreamError::Interrupted("owner stopped".into())),
        )
        .await
        .unwrap();
    let result = drain.await;
    assert!(
        result.is_ok(),
        "a winning Control terminal must stop the drain successfully: {result:?}"
    );
    drop(publisher);
}

#[test]
#[test_r::timeout("10s")]
async fn scalar_reconstruction_cannot_cancel_unvalidated_open_history() {
    for changed in [false, true] {
        let identity = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let handle = producer
            .register(
                None,
                registration(
                    &identity,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: identity.invocation.clone(),
                        root_kind: StreamRootKind::MethodResult,
                        recursive_value_path: vec![],
                    },
                    StreamSourceKind::InvocationOutput,
                ),
            )
            .await
            .unwrap()
            .value;
        for (sequence, value) in [13u32, 41].into_iter().enumerate() {
            producer
                .write_items(
                    None,
                    handle.stream_id,
                    sequence as u64,
                    StreamItemsPayload::Values(vec![
                        ProtoSchemaValue::try_from(SchemaValue::U32(value))
                            .unwrap()
                            .encode_to_vec(),
                    ]),
                )
                .await
                .unwrap();
        }
        drop(producer);
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let streams = StreamSession::new(
            producer.clone(),
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [],
        );
        let (publisher, endpoint) = test_output_stream_pair(8).unwrap();
        publisher.publish_item(SchemaValue::U32(13)).await.unwrap();
        let mut drain = Box::pin(streams.drain_registered_output(
            handle.clone(),
            endpoint,
            Arc::new(SchemaGraph::empty()),
            SchemaType::u32(),
        ));
        assert!(futures::poll!(drain.as_mut()).is_pending());
        producer
            .cancel_open(
                None,
                handle.stream_id,
                StreamTerminalAuthor::Host,
                StreamTerminal::Failed(StreamError::Interrupted("owner stopped".into())),
            )
            .await
            .unwrap();
        let winner = producer.terminal_event(&handle).await.unwrap().unwrap();
        let before = oplog.current_oplog_index().await;
        publisher
            .publish_item(SchemaValue::U32(if changed { 99 } else { 41 }))
            .await
            .unwrap();
        let result = drain.await;
        assert_eq!(result.is_ok(), !changed, "changed={changed}: {result:?}");
        assert_eq!(
            producer.terminal_event(&handle).await.unwrap(),
            Some(winner)
        );
        assert_eq!(oplog.current_oplog_index().await, before);
    }
}

// A Source terminal must be reproduced, not replaced by another scalar item.
#[test]
#[test_r::timeout("10s")]
async fn bug_finder_scalar_source_terminal_rejects_extra_item_after_exact_prefix() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: vec![],
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    for (sequence, value) in [13u32, 41, 7].into_iter().enumerate() {
        producer
            .write_items(
                None,
                handle.stream_id,
                sequence as u64,
                StreamItemsPayload::Values(vec![
                    ProtoSchemaValue::try_from(SchemaValue::U32(value))
                        .unwrap()
                        .encode_to_vec(),
                ]),
            )
            .await
            .unwrap();
    }
    producer
        .end(
            None,
            handle.stream_id,
            3,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();
    drop(producer);
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer,
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    let (publisher, endpoint) = test_output_stream_pair(8).unwrap();
    for value in [13u32, 41, 7, 99] {
        publisher
            .publish_item(SchemaValue::U32(value))
            .await
            .unwrap();
    }
    publisher.publish_end().await.unwrap();
    let result = streams
        .drain_registered_output(
            handle,
            endpoint,
            Arc::new(SchemaGraph::empty()),
            SchemaType::u32(),
        )
        .await;
    assert!(
        result.is_err(),
        "Source replay accepted an extra item in place of the recorded terminal: {result:?}"
    );
}

#[test]
#[test_r::timeout("10s")]
async fn byte_output_requires_a_terminal_but_recovers_consumer_cancellation_without_more_bytes() {
    for cancelled in [false, true] {
        let identity = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let handle = producer
            .register(
                None,
                registration(
                    &identity,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: identity.invocation.clone(),
                        root_kind: StreamRootKind::MethodResult,
                        recursive_value_path: vec![],
                    },
                    StreamSourceKind::InvocationOutput,
                ),
            )
            .await
            .unwrap()
            .value;
        if cancelled {
            producer
                .cancel_open(
                    None,
                    handle.stream_id,
                    StreamTerminalAuthor::Host,
                    StreamTerminal::ConsumerCancelled { details: None },
                )
                .await
                .unwrap();
        }
        drop(producer);
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let streams = StreamSession::new(
            producer,
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [],
        );
        let before = oplog.current_oplog_index().await;
        let (publisher, endpoint) = test_output_stream_pair(2).unwrap();
        let publisher = if cancelled {
            Some(publisher)
        } else {
            publisher.close_without_terminal();
            drop(publisher);
            None
        };
        let result = streams
            .drain_registered_output(
                handle.clone(),
                endpoint,
                Arc::new(SchemaGraph::empty()),
                SchemaType::u8(),
            )
            .await;
        if cancelled {
            result.unwrap();
            assert_eq!(before, oplog.current_oplog_index().await);
        } else {
            assert!(result.unwrap_err().contains("closed without a terminal"));
            let mut reader = streams.producer.catch_up(handle, None).await.unwrap();
            assert!(matches!(
                reader.next().await.unwrap().unwrap().payload,
                CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Failed(
                    StreamError::Interrupted(_)
                ))
            ));
            assert!(reader.next().await.unwrap().is_none());
        }
        drop(publisher);
    }
}

#[test]
async fn native_tool_results_bind_early_output_after_reconstruction_and_reject_changed_results() {
    use crate::worker::tool_result_contracts::{ToolContractUse, ToolResultContracts};
    use golem_common::model::oplog::ToolResultContract;
    use golem_common::model::tool::{
        RecordedToolInvocationOutput, SerializableCustomToolError, SerializableToolError,
        SerializableToolInvocationResult, SerializableToolRpcError, ToolInvocationOutput,
    };
    use golem_common::schema::{FromSchema, TypedSchemaValue};

    let value = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::u64()),
        SchemaValue::U64(917),
    );
    for response in [
        Ok(SerializableToolInvocationResult {
            result: Some(Box::new(value.clone())),
        }),
        Ok(SerializableToolInvocationResult { result: None }),
        Err(SerializableToolRpcError::Denied("denied tool".to_string())),
        Err(SerializableToolRpcError::RemoteToolError(Box::new(
            SerializableToolError::CustomError(Box::new(SerializableCustomToolError {
                name: "quota-exceeded".to_string(),
                payload: value,
            })),
        ))),
    ] {
        let identity = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let mut prepared =
            crate::services::worker_fork::lineage::tests::prepared(&identity.invocation);
        prepared.attempt.invocation.target = PersistedInvocationTarget::ExternalTool {
            tool_name: "native".into(),
            command_path: vec!["run".into()],
        };
        producer
            .append_session_record(None, StreamSessionRecord::Prepared(prepared))
            .await
            .unwrap();
        let mut request = registration(
            &identity,
            StreamRegistrationCoordinate::Root {
                invocation_id: identity.invocation.clone(),
                root_kind: StreamRootKind::MethodResult,
                recursive_value_path: vec![
                    StreamValuePathStep::RecordField(1),
                    StreamValuePathStep::OptionSome,
                ],
            },
            StreamSourceKind::InvocationOutput,
        );
        request.element_schema_fingerprint =
            schema_fingerprint_v1(&SchemaGraph::empty(), Some(&SchemaType::u8())).unwrap();
        request.session_mapping = Some(StreamSessionMapping {
            session_key: identity.invocation.clone(),
            attachment_id: AttachmentId::primary(
                identity.environment_id,
                &identity.agent_id,
                &identity.invocation.idempotency_key,
            )
            .unwrap(),
            role: SessionStreamRole::ToolStdout,
        });
        let handle = producer.register(None, request).await.unwrap().value;
        let mapping = StreamSessionMappingRecord {
            transport_stream_id: 47,
            handle: handle.clone(),
            role: SessionStreamRole::ToolStdout,
        };
        producer
            .write_items(
                None,
                handle.stream_id,
                0,
                StreamItemsPayload::PackedU8(vec![5, 128]),
            )
            .await
            .unwrap();
        producer
            .end(
                None,
                handle.stream_id,
                2,
                StreamTerminalAuthor::Guest,
                StreamTerminal::Finished,
            )
            .await
            .unwrap();
        // Rebuild before binding: an already registered output must not be registered again.
        drop(producer);
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let binding = producer
            .local_binding(47, &handle, SessionStreamRole::ToolStdout)
            .await
            .unwrap();
        let streams = StreamSession::open(
            producer.clone(),
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [binding.clone()],
        )
        .await
        .unwrap()
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
        let contracts = Arc::new(ToolResultContracts::seeded(&Default::default()));
        let envelope = |outcome| {
            let (output, declared) =
                RecordedToolInvocationOutput::from_output(ToolInvocationOutput {
                    outcome,
                    stdout: Some(SchemaValueStream::from_host_endpoint(
                        RegisteredOutputStream {
                            transport_stream_id: 47,
                            role: SessionStreamRole::ToolStdout,
                        },
                    )),
                    stderr: None,
                });
            let contract = declared.map(|schema| {
                ToolContractUse::new(
                    contracts.clone(),
                    ToolResultContract {
                        result: Some(schema),
                    },
                )
            });
            (output, contract)
        };
        let (output, contract) = envelope(response.clone());
        streams
            .materialize_tool_output(output, contract, ComponentRevision::INITIAL)
            .await
            .unwrap();
        let recorded_index = oplog.current_oplog_index().await;
        assert_eq!(streams.materialized_mappings(), vec![mapping.clone()]);
        assert_eq!(streams.binding(47), Some(binding.clone()));
        drop(streams);
        drop(producer);
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let streams = StreamSession::open(
            producer,
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [binding.clone()],
        )
        .await
        .unwrap()
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
        let recorded = streams.persisted_result().await.unwrap().unwrap();
        streams.recover_session_mappings().await.unwrap();
        assert_eq!(streams.materialized_mappings(), vec![mapping.clone()]);
        assert_eq!(streams.binding(47), Some(binding));
        assert_eq!(recorded.mappings, vec![mapping]);
        let decoded = decode_recursive_stream_value(recorded.value, |id, path| {
            assert_eq!(id, 47);
            assert_eq!(
                path,
                &[
                    StreamValuePathStep::RecordField(1),
                    StreamValuePathStep::OptionSome
                ]
            );
            Ok(SchemaValueStream::from_host_endpoint(()))
        })
        .unwrap();
        assert_eq!(
            ToolInvocationOutput::from_value(&decoded).unwrap().outcome,
            response
        );
        let (output, contract) = envelope(response.clone());
        streams
            .materialize_tool_output(output, contract, ComponentRevision::INITIAL)
            .await
            .unwrap();
        assert_eq!(oplog.current_oplog_index().await, recorded_index);
        let (changed, contract) =
            envelope(Err(SerializableToolRpcError::Denied("different".into())));
        assert!(
            streams
                .materialize_tool_output(changed, contract, ComponentRevision::INITIAL)
                .await
                .is_err()
        );
        assert_eq!(oplog.current_oplog_index().await, recorded_index);
    }
}

#[test]
#[test_r::timeout("15s")]
async fn foreign_cancellation_recovery_applies_persisted_intent_without_delete_retry() {
    for remote_session in [false, true] {
        let local = identity();
        let mut remote = identity();
        remote.agent_id = crate::test_agent_id(&format!("{}-remote", remote.agent_id));
        remote.invocation.callee = remote.agent_id;
        let remote_oplog = Arc::new(TestOplog::default());
        let remote_producer = DurableStreamStore::load(
            remote_oplog.clone(),
            remote.environment_id,
            remote.agent_id,
            remote.fingerprint,
            None,
        )
        .await
        .unwrap();
        let handle = remote_producer
            .register(
                None,
                registration(
                    &remote,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: remote.invocation.clone(),
                        root_kind: StreamRootKind::MethodResult,
                        recursive_value_path: Vec::new(),
                    },
                    StreamSourceKind::InvocationOutput,
                ),
            )
            .await
            .unwrap()
            .value;
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            local.environment_id,
            local.agent_id,
            local.fingerprint,
            None,
        )
        .await
        .unwrap();
        let session_reference = if remote_session {
            StreamRegistrationInvocation::Remote(remote.invocation.clone())
        } else {
            StreamRegistrationInvocation::Local(local.invocation.idempotency_key)
        };
        producer
            .append_session_record(
                None,
                StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: session_reference.clone(),
                    mapping: StreamBindingRecord {
                        transport_stream_id: 17,
                        source: StreamRecordReference::Foreign(handle.clone()),
                        role: SessionStreamRole::Output,
                    },
                }),
            )
            .await
            .unwrap();
        producer
            .append_session_record(
                None,
                StreamSessionRecord::ConsumerCancelIntent(StreamConsumerCancelIntentRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: session_reference.clone(),
                    source: StreamRecordReference::Foreign(handle.clone()),
                    consumer_invocation: local.invocation.idempotency_key,
                    epoch: 3,
                    cancellation: consumer_cancellation(
                        SessionStreamRole::Output,
                        Some("persisted remote cancellation".into()),
                    ),
                }),
            )
            .await
            .unwrap();
        drop(producer);
        let producer = DurableStreamStore::load(
            oplog.clone(),
            local.environment_id,
            local.agent_id,
            local.fingerprint,
            None,
        )
        .await
        .unwrap();
        let streams = StreamSession::new(producer, oplog, session_reference, [])
            .with_auth_ctx(Arc::new(AuthCtx::System))
            .with_rpc(Arc::new(AttachedProducerRpc {
                producer: remote_producer,
                cancellation_owner: None,
                stall_next_cancel: true.into(),
                scripted_reads: Mutex::default(),
                pending_read: Mutex::default(),
                read_requests: Mutex::default(),
            }));
        let metadata = streams.current_control_metadata().await.unwrap();
        let intent = metadata
            .cancellation_intent(&StreamRecordReference::Foreign(handle.clone()))
            .unwrap();
        let key = streams
            .cancellation_attachment_key(&handle, intent)
            .unwrap();
        assert_eq!(key.consumer_invocation, local.invocation);
        assert_eq!(key.epoch, 3);
        assert_eq!(metadata.topology_count(), 0);
        drop(metadata);
        let before = remote_oplog.current_oplog_index().await;
        let error = streams
            .reconcile_foreign_cancellation_intents(Duration::from_millis(10))
            .await
            .unwrap_err();
        assert_eq!(error, SessionError::RecoveryRequired);
        assert_eq!(remote_oplog.current_oplog_index().await, before);
        assert!(
            streams
                .current_control_metadata()
                .await
                .unwrap()
                .has_cancellation_intents()
        );
        streams
            .producer
            .run_lifecycle(None, 0, |_, _context| async { Ok::<_, SessionError>(()) })
            .await
            .expect("remote timeout must not poison the local producer");
        streams
            .reconcile_foreign_cancellation_intents(Duration::from_secs(1))
            .await
            .unwrap();
        let after = remote_oplog.current_oplog_index().await;
        assert_eq!(after, before.next());
        let OplogEntry::StreamTerminal { record, .. } =
            remote_oplog.read(TEST_READ, after).await.unwrap()
        else {
            panic!("remote cancellation was not committed");
        };
        let record = remote_oplog.download_payload(record).await.unwrap();
        assert_ne!(record.stream_id.0, OplogIndex::NONE);
        assert_eq!(record.authored_by, StreamTerminalAuthor::Host);
        assert_eq!(
            record.terminal,
            StreamTerminal::ConsumerCancelled {
                details: Some("persisted remote cancellation".into())
            }
        );
        assert!(
            !streams
                .current_control_metadata()
                .await
                .unwrap()
                .has_cancellation_intents()
        );
        let local_after = streams.oplog.current_oplog_index().await;
        streams
            .reconcile_foreign_cancellation_intents(Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(remote_oplog.current_oplog_index().await, after);
        assert_eq!(streams.oplog.current_oplog_index().await, local_after);
    }
}

#[test]
#[test_r::timeout("15s")]
async fn foreign_cancellation_can_drain_its_local_owner_from_the_rpc_callback() {
    retirement_from_foreign_rpc(false).await;
}

#[test]
#[test_r::timeout("15s")]
async fn foreign_preparation_releases_local_owner_when_rpc_requests_retirement() {
    retirement_from_foreign_rpc(true).await;
}

struct AttachedInput {
    oplog: Arc<TestOplog>,
    producer: Arc<DurableStreamStore>,
    attempt_id: AttemptId,
}

async fn attach_local_input(local: &TestIdentity, handle: &DurableStreamHandle) -> AttachedInput {
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        local.environment_id,
        local.agent_id,
        local.fingerprint,
        None,
    )
    .await
    .unwrap();
    let attachment_id = AttachmentId::primary(
        local.environment_id,
        &local.agent_id,
        &local.invocation.idempotency_key,
    )
    .unwrap();
    let attempt_id = AttemptId::fresh();
    let pending_invocation_oplog_index = append_prepared_pending(
        &producer,
        &oplog,
        local,
        attachment_id,
        attempt_id,
        handle,
        SessionStreamRole::Input,
    )
    .await;
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Attached(StreamSessionAttachedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: local.invocation.idempotency_key,
                acceptance: oplog.session_acceptance(&local.invocation.idempotency_key),
                attachment_id,
                attempt_id,
                epoch: 1,
                pending_invocation_oplog_index,
            }),
        )
        .await
        .unwrap();
    AttachedInput {
        oplog,
        producer,
        attempt_id,
    }
}

/// A foreign mapping prepared while this agent's oplog is already fenced must fail as a fence and
/// leave the session unlocked.
///
/// Activating a foreign mapping is one of the paths that runs while a shard is being taken away:
/// it writes a session record, so a latched fence has to stop it rather than let it record a
/// mapping the new owner will never see. The session lock matters as much as the error - a
/// preparation that failed while holding it would strand every later call on this session, and the
/// agent is about to be given up, not restarted.
#[test]
#[test_r::timeout("15s")]
async fn a_fenced_oplog_refuses_a_foreign_mapping_and_releases_the_session() {
    let local = identity();
    let mut remote = identity();
    remote.agent_id = crate::test_agent_id(&format!("{}-remote", remote.agent_id));
    remote.invocation.callee = remote.agent_id;
    let remote_producer = DurableStreamStore::load(
        Arc::new(TestOplog::default()),
        remote.environment_id,
        remote.agent_id,
        remote.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = remote_producer
        .register(
            None,
            registration(
                &remote,
                StreamRegistrationCoordinate::Root {
                    invocation_id: remote.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;

    let AttachedInput {
        oplog,
        producer,
        attempt_id,
    } = attach_local_input(&local, &handle).await;
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(local.invocation.idempotency_key),
        [StreamSessionMappingRecord {
            transport_stream_id: 7,
            handle: handle.clone(),
            role: SessionStreamRole::Input,
        }],
    )
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())))
    .with_attachment(1, attempt_id)
    .with_rpc(Arc::new(AttachedProducerRpc {
        producer: remote_producer,
        cancellation_owner: None,
        stall_next_cancel: Default::default(),
        scripted_reads: Mutex::default(),
        pending_read: Mutex::default(),
        read_requests: Mutex::default(),
    }))
    .with_auth_ctx(Arc::new(AuthCtx::System));

    let committed_before = oplog.committed_length();
    // Both halves of what a real fenced oplog does: the latch every reader consults, and the
    // refusal an add itself gets once it has latched (`PrimaryOplogState::refuse_if_fenced`).
    oplog.latch_fence(test_fence());
    oplog.refuse_adds(test_fence());

    let error = tokio::time::timeout(
        Duration::from_secs(5),
        streams.prepare_foreign_mapping(
            StreamSessionMappingRecord {
                transport_stream_id: 7,
                handle,
                role: SessionStreamRole::Input,
            },
            1,
        ),
    )
    .await
    .expect("a foreign mapping on a fenced oplog hung instead of failing")
    .unwrap_err();

    assert!(
        matches!(error, SessionError::Fenced(_)),
        "a foreign mapping on a fenced oplog must report the fence itself, so the caller reroutes \
         instead of treating it as a local failure, got {error}"
    );
    assert_eq!(
        oplog.committed_length(),
        committed_before,
        "nothing may be committed for a mapping the storage refused"
    );
    assert!(
        streams.session_lock.try_lock().is_ok(),
        "the session lock has to be released, or every later call on this session strands"
    );
}

async fn retirement_from_foreign_rpc(prepare: bool) {
    let local = identity();
    let mut remote = identity();
    remote.agent_id = crate::test_agent_id(&format!("{}-remote", remote.agent_id));
    remote.invocation.callee = remote.agent_id;
    let remote_producer = DurableStreamStore::load(
        Arc::new(TestOplog::default()),
        remote.environment_id,
        remote.agent_id,
        remote.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = remote_producer
        .register(
            None,
            registration(
                &remote,
                StreamRegistrationCoordinate::Root {
                    invocation_id: remote.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let AttachedInput {
        oplog,
        producer,
        attempt_id,
    } = attach_local_input(&local, &handle).await;
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(local.invocation.idempotency_key),
        [StreamSessionMappingRecord {
            transport_stream_id: 7,
            handle: handle.clone(),
            role: SessionStreamRole::Input,
        }],
    )
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())))
    .with_attachment(1, attempt_id)
    .with_rpc(Arc::new(AttachedProducerRpc {
        producer: remote_producer,
        cancellation_owner: Some(producer.clone()),
        stall_next_cancel: Default::default(),
        scripted_reads: Mutex::default(),
        pending_read: Mutex::default(),
        read_requests: Mutex::default(),
    }))
    .with_auth_ctx(Arc::new(AuthCtx::System));
    if prepare {
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            streams.prepare_foreign_mapping(
                StreamSessionMappingRecord {
                    transport_stream_id: 7,
                    handle,
                    role: SessionStreamRole::Input,
                },
                1,
            ),
        )
        .await
        .expect("remote preparation prevented local retirement")
        .unwrap_err();
        assert_eq!(error, SessionError::RecoveryRequired);
        producer.wait_durable_drained().await;
        assert!(streams.session_lock.try_lock().is_ok());
        return;
    }
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        streams.cancel_stream(
            7,
            consumer_cancellation(SessionStreamRole::Input, Some("reader dropped".into())),
            None,
        ),
    )
    .await
    .expect("RPC callback could not drain local producer")
    .unwrap_err();
    assert_eq!(error, SessionError::RecoveryRequired);
    assert!(matches!(
        producer.ensure_healthy(),
        Err(StreamStoreError::RecoveryRequired)
    ));
    let restarted = DurableStreamStore::load(
        oplog.clone(),
        local.environment_id,
        local.agent_id,
        local.fingerprint,
        None,
    )
    .await
    .unwrap();
    let recovered = StreamSession::new(
        restarted,
        oplog,
        StreamRegistrationInvocation::Local(local.invocation.idempotency_key),
        [StreamSessionMappingRecord {
            transport_stream_id: 7,
            handle: handle.clone(),
            role: SessionStreamRole::Input,
        }],
    );
    let metadata = recovered.current_control_metadata().await.unwrap();
    let source = StreamRecordReference::Foreign(handle.clone());
    let intent = metadata.cancellation_intent(&source).unwrap();
    assert_eq!(intent.epoch, 1);
    assert_eq!(
        intent.cancellation,
        consumer_cancellation(SessionStreamRole::Input, Some("reader dropped".into()))
    );
    assert!(streams.session_lock.try_lock().is_ok());
}

#[test]
async fn completed_output_reconstruction_does_not_require_an_attachment() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    assert!(
        futures::poll!(std::pin::pin!(streams.wait_for_active_attachment(&handle))).is_pending(),
        "an open output still requires an attachment"
    );
    producer
        .end(
            None,
            handle.stream_id,
            0,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();
    drop(streams);
    drop(producer);
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer,
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    tokio::time::timeout(
        Duration::from_secs(1),
        streams.wait_for_active_attachment(&handle),
    )
    .await
    .expect("a terminal output must reconstruct without a consumer attachment")
    .unwrap();
}

#[test]
async fn same_owner_foreign_cancellation_requires_routed_authority() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 17,
        handle: handle.clone(),
        role: SessionStreamRole::Output,
    };
    let session_reference =
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key);
    let intent = StreamConsumerCancelIntentRecord {
        format_version: DURABLE_STREAM_FORMAT_VERSION,
        session_key: session_reference.clone(),
        consumer_invocation: identity.invocation.idempotency_key,
        source: StreamRecordReference::Foreign(handle),
        epoch: 1,
        cancellation: consumer_cancellation(SessionStreamRole::Output, None),
    };
    for record in [
        StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            session_key: session_reference.clone(),
            mapping: StreamBindingRecord::foreign(&mapping),
        }),
        StreamSessionRecord::ConsumerCancelIntent(intent.clone()),
    ] {
        producer.append_session_record(None, record).await.unwrap();
    }
    let streams = StreamSession::new(producer.clone(), oplog.clone(), session_reference, []);
    let before = oplog.current_oplog_index().await;
    let live = streams.clone();
    let error = producer
        .run_admitted(None, 0, true, move |_, admission| async move {
            let guard = live.session_lock.lock().await;
            live.apply_cancel_intent_owned(&admission, mapping, intent, guard)
                .await
        })
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "foreign durable stream cancellation routing is unavailable"
    );
    assert_eq!(oplog.current_oplog_index().await, before);
    assert_eq!(
        streams
            .reconcile_foreign_cancellation_intents(Duration::from_secs(1))
            .await
            .unwrap_err()
            .to_string(),
        "foreign cancellation routing is unavailable"
    );
    assert_eq!(oplog.current_oplog_index().await, before);
}

#[test]
async fn local_cancellation_intent_recovers_without_retry_and_preserves_terminal() {
    for already_ended in [false, true] {
        let identity = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let handle = producer
            .register(
                None,
                registration(
                    &identity,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: identity.invocation.clone(),
                        root_kind: StreamRootKind::MethodResult,
                        recursive_value_path: Vec::new(),
                    },
                    StreamSourceKind::InvocationOutput,
                ),
            )
            .await
            .unwrap()
            .value;
        producer
            .append_session_record(
                None,
                StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: StreamRegistrationInvocation::Local(
                        identity.invocation.idempotency_key,
                    ),
                    mapping: StreamBindingRecord {
                        transport_stream_id: 17,
                        source: producer
                            .local_binding(17, &handle, SessionStreamRole::Output)
                            .await
                            .unwrap()
                            .source,
                        role: SessionStreamRole::Output,
                    },
                }),
            )
            .await
            .unwrap();
        if already_ended {
            producer
                .end(
                    None,
                    handle.stream_id,
                    0,
                    StreamTerminalAuthor::Guest,
                    StreamTerminal::Finished,
                )
                .await
                .unwrap();
        }
        producer
            .append_session_record(
                None,
                StreamSessionRecord::ConsumerCancelIntent(StreamConsumerCancelIntentRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: StreamRegistrationInvocation::Local(
                        identity.invocation.idempotency_key,
                    ),
                    consumer_invocation: identity.invocation.idempotency_key,
                    source: producer
                        .local_binding(17, &handle, SessionStreamRole::Output)
                        .await
                        .unwrap()
                        .source,
                    epoch: 7,
                    cancellation: consumer_cancellation(
                        SessionStreamRole::Output,
                        Some("consumer gone before restart".into()),
                    ),
                }),
            )
            .await
            .unwrap();
        let before = oplog.current_oplog_index().await;
        drop(producer);
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let recovered = StreamSession::new(
            producer,
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [],
        );
        let key = recovered.attachment_key(&handle, 7).unwrap();
        let mapping = StreamSessionMappingRecord {
            transport_stream_id: 17,
            handle: handle.clone(),
            role: SessionStreamRole::Output,
        };
        let mut metadata = recovered.current_control_metadata().await.unwrap().clone();
        metadata.set_topology_epoch_for_test(9);
        let intent = metadata
            .cancellation_intent(
                &recovered
                    .producer
                    .local_binding(17, &handle, SessionStreamRole::Output)
                    .await
                    .unwrap()
                    .source,
            )
            .unwrap()
            .clone();
        assert!(
            metadata
                .has_committed_cancellation(&key, &mapping, &intent)
                .unwrap()
        );
        let mut changed = intent.clone();
        changed.cancellation.terminal = StreamTerminal::ConsumerCancelled { details: None };
        assert!(
            !metadata
                .has_committed_cancellation(&key, &mapping, &changed)
                .unwrap()
        );
        for cancellation in [
            StreamCancellationRequest {
                authored_by: StreamTerminalAuthor::Guest,
                ..intent.cancellation.clone()
            },
            StreamCancellationRequest {
                direction: SessionStreamRole::Input,
                ..intent.cancellation.clone()
            },
            StreamCancellationRequest {
                side: StreamEndpointSide::Producer,
                ..intent.cancellation.clone()
            },
            StreamCancellationRequest {
                terminal: StreamTerminal::Failed(StreamError::Interrupted(
                    "consumer gone before restart".into(),
                )),
                ..intent.cancellation.clone()
            },
        ] {
            let changed = StreamConsumerCancelIntentRecord {
                cancellation,
                ..intent.clone()
            };
            assert!(
                !metadata
                    .has_committed_cancellation(&key, &mapping, &changed)
                    .unwrap()
            );
        }
        let mut stale_key = key.clone();
        stale_key.epoch = 6;
        assert!(
            !metadata
                .has_committed_cancellation(&stale_key, &mapping, &intent)
                .unwrap()
        );
        let mut wrong_mapping = mapping.clone();
        wrong_mapping.transport_stream_id = 18;
        assert!(
            !metadata
                .has_committed_cancellation(&key, &wrong_mapping, &intent)
                .unwrap()
        );
        metadata.clear_cancellation_intents_for_test();
        assert!(
            !metadata
                .has_committed_cancellation(&key, &mapping, &intent)
                .unwrap()
        );
        recovered
            .reconcile_local_cancellation_intents(None)
            .await
            .unwrap();
        let after = oplog.current_oplog_index().await;
        assert_eq!(
            after.as_u64(),
            before.as_u64() + u64::from(!already_ended) + 1
        );
        let OplogEntry::StreamSession { record, .. } = oplog.read(TEST_READ, after).await.unwrap()
        else {
            panic!("missing cancellation applied receipt");
        };
        let StreamSessionRecord::ConsumerCancelApplied(receipt) =
            oplog.download_payload(record).await.unwrap()
        else {
            panic!("unexpected cancellation applied receipt");
        };
        assert_eq!(receipt.intent, intent);
        assert!(
            !recovered
                .current_control_metadata()
                .await
                .unwrap()
                .has_cancellation_intents()
        );
        if !already_ended {
            let OplogEntry::StreamTerminal { record, .. } =
                oplog.read(TEST_READ, before.next()).await.unwrap()
            else {
                panic!("missing recovered cancellation terminal");
            };
            let record = oplog.download_payload(record).await.unwrap();
            assert_ne!(record.stream_id.0, OplogIndex::NONE);
            assert_eq!(record.authored_by, StreamTerminalAuthor::Host);
            assert_eq!(
                record.terminal,
                StreamTerminal::ConsumerCancelled {
                    details: Some("consumer gone before restart".into())
                }
            );
        }
        recovered
            .reconcile_local_cancellation_intents(None)
            .await
            .unwrap();
        assert_eq!(oplog.current_oplog_index().await, after);
    }
}

/// Reads an item and a terminal through the observer-enabled tool input path.
async fn producer_cancel_observed_at_the_end_of_input(
    terminal: StreamTerminal,
) -> Option<StreamError> {
    let (producer, streams, reader, handle) = backpressured_session_input().await;
    drop(reader);
    match terminal {
        StreamTerminal::Finished => {
            producer
                .end(
                    None,
                    handle.stream_id,
                    1,
                    StreamTerminalAuthor::Guest,
                    StreamTerminal::Finished,
                )
                .await
                .unwrap();
        }
        terminal => producer
            .cancel_open(None, handle.stream_id, StreamTerminalAuthor::Host, terminal)
            .await
            .unwrap(),
    }
    let observed = Arc::new(OnceLock::new());
    let mut consumer = DurableInputProducer::new(
        streams
            .endpoint(handle, 0, SessionStreamRole::Input)
            .await
            .unwrap(),
    )
    .with_producer_cancel_observer(observed.clone());
    assert!(matches!(
        consumer.receive_value(None).await.unwrap(),
        Some(DurableInputEvent::Item(SchemaValue::U8(1), ..))
    ));
    assert_eq!(observed.get(), None);
    // Tools receive the error from the observer, not as a trap in the byte source.
    assert!(matches!(
        consumer.receive_value(None).await.unwrap(),
        Some(DurableInputEvent::Terminal {
            terminal: StreamTerminal::Finished,
            ..
        })
    ));
    observed.get().cloned()
}

#[test]
#[test_r::timeout("15s")]
async fn a_producer_cancel_ends_the_input_and_reports_its_reason() {
    for error in [
        StreamError::Interrupted("input deleted".into()),
        StreamError::Trapped("producer trapped".into()),
        StreamError::ResourceExhausted("memory limit".into()),
        StreamError::Abandoned,
        StreamError::Cancelled,
        StreamError::Failed(Box::new(TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::u64()),
            SchemaValue::U64(917),
        ))),
    ] {
        assert_eq!(
            producer_cancel_observed_at_the_end_of_input(StreamTerminal::Failed(error.clone()))
                .await,
            Some(error),
        );
    }
    assert_eq!(
        producer_cancel_observed_at_the_end_of_input(StreamTerminal::ConsumerCancelled {
            details: Some("session completed with unread input".into()),
        })
        .await,
        Some(StreamError::Cancelled),
    );
    assert_eq!(
        producer_cancel_observed_at_the_end_of_input(StreamTerminal::Finished).await,
        None
    );
}

#[test]
#[test_r::timeout("15s")]
async fn ordinary_input_propagates_producer_failure_instead_of_eof() {
    for terminal in [
        StreamTerminal::Failed(StreamError::Interrupted("input deleted".into())),
        StreamTerminal::Failed(StreamError::Trapped("producer trapped".into())),
        StreamTerminal::Failed(StreamError::ResourceExhausted("memory limit".into())),
        StreamTerminal::Failed(StreamError::Abandoned),
        StreamTerminal::Failed(StreamError::Cancelled),
        StreamTerminal::ConsumerCancelled {
            details: Some("session completed with unread input".into()),
        },
    ] {
        let (producer, streams, reader, handle) = backpressured_session_input().await;
        drop(reader);
        producer
            .cancel_open(
                None,
                handle.stream_id,
                StreamTerminalAuthor::Host,
                terminal.clone(),
            )
            .await
            .unwrap();
        let mut consumer = DurableInputProducer::new(
            streams
                .endpoint(handle, 0, SessionStreamRole::Input)
                .await
                .unwrap(),
        );
        assert!(matches!(
            consumer.receive_value(None).await.unwrap(),
            Some(DurableInputEvent::Item(SchemaValue::U8(1), ..))
        ));
        assert!(matches!(
            consumer.receive_value(None).await.unwrap(),
            Some(DurableInputEvent::Terminal {
                authored_by: StreamTerminalAuthor::Host,
                terminal: ref actual,
            }) if actual == &terminal
        ));
    }
}

#[test]
#[test_r::timeout("15s")]
async fn protocol_failure_preserves_author_and_terminal_after_cold_reconstruction() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let mut mappings = Vec::new();
    for (transport_stream_id, role, root_kind, source_kind) in [
        (
            7,
            SessionStreamRole::Input,
            StreamRootKind::MethodInput,
            StreamSourceKind::AgentHostedInput,
        ),
        (
            17,
            SessionStreamRole::Output,
            StreamRootKind::MethodResult,
            StreamSourceKind::InvocationOutput,
        ),
    ] {
        let handle = producer
            .register(
                None,
                registration(
                    &identity,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: identity.invocation.clone(),
                        root_kind,
                        recursive_value_path: Vec::new(),
                    },
                    source_kind,
                ),
            )
            .await
            .unwrap()
            .value;
        mappings.push(StreamSessionMappingRecord {
            transport_stream_id,
            handle,
            role,
        });
    }
    let session = open_local_session(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        mappings.clone(),
    )
    .await
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
    session.fail_protocol("invalid frame".into()).await.unwrap();
    let expected = StreamTerminal::Failed(StreamError::Interrupted("invalid frame".into()));
    let committed = oplog.current_oplog_index().await;
    let mut terminal_records = Vec::new();
    for (_, entry) in oplog
        .read_exact(TEST_READ, OplogIndex::INITIAL, committed.as_u64())
        .await
        .unwrap()
    {
        if let OplogEntry::StreamTerminal { record, .. } = entry {
            let terminal = oplog.download_payload(record).await.unwrap();
            assert_eq!(terminal.authored_by, StreamTerminalAuthor::Protocol);
            assert_eq!(terminal.terminal, expected);
            terminal_records.push(terminal.stream_id);
        }
    }
    assert_eq!(terminal_records.len(), 2);
    for mapping in &mappings {
        let binding = local_binding(&producer, mapping).await;
        assert!(
            terminal_records
                .iter()
                .any(|id| StreamRecordReference::Local(*id) == binding.source)
        );
    }
    drop(session);
    drop(producer);
    let reconstructed = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    for mapping in mappings {
        let mut reader = reconstructed.catch_up(mapping.handle, None).await.unwrap();
        let terminal = reader.next().await.unwrap().unwrap();
        assert_eq!(
            terminal.terminal_author,
            Some(StreamTerminalAuthor::Protocol)
        );
        assert_eq!(
            terminal.payload,
            CommittedProducerStreamEventPayload::Terminal(expected.clone())
        );
        assert!(reader.next().await.unwrap().is_none());
    }
    assert_eq!(oplog.current_oplog_index().await, committed);
}

#[test]
#[test_r::timeout("15s")]
async fn session_cancellation_retains_history_and_is_idempotent_under_backpressure() {
    let (producer, streams, mut reader, handle) = backpressured_session_input().await;
    let identity = identity();
    let mut outputs = Vec::new();
    for index in 0..2 {
        let output = producer
            .register(
                None,
                registration(
                    &identity,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: identity.invocation.clone(),
                        root_kind: StreamRootKind::MethodResult,
                        recursive_value_path: vec![StreamValuePathStep::RecordField(index)],
                    },
                    StreamSourceKind::InvocationOutput,
                ),
            )
            .await
            .unwrap()
            .value;
        streams
            .append_record(
                None,
                StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: StreamRegistrationInvocation::Local(
                        streams.session_key.idempotency_key,
                    ),
                    mapping: StreamBindingRecord {
                        transport_stream_id: 17 + u64::from(index),
                        source: producer
                            .local_binding(
                                17 + u64::from(index),
                                &output,
                                SessionStreamRole::Output,
                            )
                            .await
                            .unwrap()
                            .source,
                        role: SessionStreamRole::Output,
                    },
                }),
            )
            .await
            .unwrap();
        if index == 1 {
            producer
                .end(
                    None,
                    output.stream_id,
                    0,
                    StreamTerminalAuthor::Guest,
                    StreamTerminal::Finished,
                )
                .await
                .unwrap();
        }
        outputs.push(output);
    }
    assert!(streams.cancel_session_streams().await.unwrap());
    let committed = streams.oplog.current_oplog_index().await;
    let metadata = streams.current_control_metadata().await.unwrap();
    assert!(metadata.cancellation_requested());
    let source = producer
        .local_binding(7, &handle, SessionStreamRole::Input)
        .await
        .unwrap()
        .source;
    let intent = metadata.cancellation_intent(&source).unwrap();
    assert_eq!(
        intent.cancellation,
        producer_interruption(SessionStreamRole::Input, "session deleted")
    );
    assert_eq!(intent.epoch, 1);
    drop(metadata);
    assert!(streams.cancel_session_streams().await.unwrap());
    assert_eq!(streams.oplog.current_oplog_index().await, committed);
    let item = reader.next().await.unwrap().unwrap();
    assert_eq!(
        item.payload,
        CommittedProducerStreamEventPayload::PackedU8(1)
    );
    let terminal = reader.next().await.unwrap().unwrap();
    assert_eq!(terminal.producer_sequence, 1);
    assert_eq!(
        terminal.payload,
        CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Failed(
            StreamError::Interrupted("session deleted".into())
        ))
    );
    assert!(reader.next().await.unwrap().is_none());
    assert!(
        producer
            .input_high_water(handle.stream_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
    );

    for (index, output) in outputs.into_iter().enumerate() {
        let mut output_reader = producer.catch_up(output, None).await.unwrap();
        let terminal = output_reader.next().await.unwrap().unwrap();
        assert_eq!(
            terminal.payload,
            if index == 0 {
                CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Failed(
                    StreamError::Interrupted("session deleted".into()),
                ))
            } else {
                CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Finished)
            }
        );
        assert!(output_reader.next().await.unwrap().is_none());
    }

    let mut unknown_key = streams.session_key.clone();
    unknown_key.idempotency_key = uuid::Uuid::from_u128(401).into();
    let unknown = StreamSession::new(
        producer,
        streams.oplog.clone(),
        StreamRegistrationInvocation::Local(unknown_key.idempotency_key),
        [],
    );
    assert!(!unknown.cancel_session_streams().await.unwrap());
    assert_eq!(streams.oplog.current_oplog_index().await, committed);
}

#[test]
#[test_r::timeout("15s")]
async fn late_output_cancellation_selects_fields_and_preserves_replay_drains() {
    for target in [
        None,
        Some(SessionStreamRole::Input),
        Some(SessionStreamRole::Output),
    ] {
        let (producer, streams, reader, _) = backpressured_session_input().await;
        drop(reader);
        match target {
            None => {
                streams.cancel_session_streams().await.unwrap();
            }
            Some(role) => {
                streams
                    .append_record(
                        None,
                        StreamSessionRecord::Tombstoned(StreamSlotTombstonedRecord {
                            format_version: DURABLE_STREAM_FORMAT_VERSION,
                            session_key: StreamRegistrationInvocation::Local(
                                streams.session_key.idempotency_key,
                            ),
                            slot: "right".into(),
                            role,
                        }),
                    )
                    .await
                    .unwrap();
            }
        }
        let root = SchemaType::record(
            ["left", "right"]
                .into_iter()
                .map(|name| NamedFieldType {
                    name: name.into(),
                    body: SchemaType::stream(Some(SchemaType::u8())),
                    metadata: Default::default(),
                })
                .collect(),
        );
        for replay in [false, true] {
            let (left_sender, left) = test_output_stream_pair(1).unwrap();
            let (right_sender, right) = test_output_stream_pair(1).unwrap();
            let value = SchemaValue::Record {
                fields: vec![
                    SchemaValue::Stream(SchemaValueStream::from_host_endpoint(left)),
                    SchemaValue::Stream(SchemaValueStream::from_host_endpoint(right)),
                ],
            };
            let session = streams.clone();
            let root = root.clone();
            let MaterializedResult { drains, .. } = producer
                .run_admitted(None, 0, false, move |_, admission| async move {
                    session
                        .materialize_result_owned(
                            &admission,
                            value,
                            SchemaGraph::anonymous(root.clone()),
                            root,
                            ComponentRevision::INITIAL,
                            None,
                        )
                        .await
                })
                .await
                .unwrap();
            let expected_cancelled = match target {
                None => 2,
                Some(SessionStreamRole::Output) => 1,
                _ => 0,
            };
            assert_eq!(
                drains.len(),
                if replay { 2 } else { 2 - expected_cancelled }
            );
            let result = local_result(&streams).await.unwrap().unwrap();
            let mappings = producer
                .materialize_bindings(&result.stream_bindings)
                .await
                .unwrap();
            for (position, mapping) in mappings.iter().enumerate() {
                assert_eq!(
                    producer
                        .input_high_water(mapping.handle.stream_id)
                        .await
                        .unwrap()
                        .is_some_and(|watermark| watermark.terminal),
                    target.is_none()
                        || (target == Some(SessionStreamRole::Output) && position == 1)
                );
            }
            drop(drains);
            drop((left_sender, right_sender));
        }
    }
}

#[test]
#[test_r::timeout("15s")]
async fn cancelled_forwarded_result_persists_intent_without_remote_activation() {
    let (producer, streams, reader, _) = backpressured_session_input().await;
    drop(reader);
    streams.cancel_session_streams().await.unwrap();
    let mut remote = identity();
    remote.agent_id = crate::test_agent_id(&format!("{}-remote", remote.agent_id));
    remote.invocation.callee = remote.agent_id;
    let remote_oplog = Arc::new(TestOplog::default());
    let remote_producer = DurableStreamStore::load(
        remote_oplog.clone(),
        remote.environment_id,
        remote.agent_id,
        remote.fingerprint,
        None,
    )
    .await
    .unwrap();
    let root = SchemaType::stream(Some(SchemaType::u8()));
    let graph = SchemaGraph::anonymous(root.clone());
    let mut request = registration(
        &remote,
        StreamRegistrationCoordinate::Root {
            invocation_id: remote.invocation.clone(),
            root_kind: StreamRootKind::MethodResult,
            recursive_value_path: vec![],
        },
        StreamSourceKind::InvocationOutput,
    );
    request.element_schema_fingerprint =
        schema_fingerprint_v1(&graph, Some(&SchemaType::u8())).unwrap();
    let handle = remote_producer.register(None, request).await.unwrap().value;
    let before = remote_oplog.current_oplog_index().await;
    for _ in 0..2 {
        let result = SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
            forwarded_input(&streams, handle.clone()).await,
        ));
        streams
            .materialize_result(result, &graph, &root, ComponentRevision::INITIAL)
            .await
            .unwrap();
    }
    let metadata = streams.current_control_metadata().await.unwrap();
    let source = StreamRecordReference::Foreign(handle.clone());
    let intent = metadata.cancellation_intent(&source).unwrap();
    assert_eq!(intent.cancellation.direction, SessionStreamRole::Output);
    assert_eq!(intent.cancellation.side, StreamEndpointSide::Consumer);
    assert_eq!(intent.cancellation.authored_by, StreamTerminalAuthor::Host);
    assert!(matches!(
        intent.cancellation.terminal,
        StreamTerminal::Failed(StreamError::Interrupted(_))
    ));
    assert_eq!(metadata.topology_count(), 0);
    assert!(metadata.has_persisted_source(&source, SessionStreamRole::Output));
    assert_eq!(remote_oplog.current_oplog_index().await, before);
    drop(metadata);
    let persisted = local_result(&streams).await.unwrap().unwrap();
    assert_eq!(persisted.stream_bindings[0].source, source);
    producer
        .run_lifecycle(None, 0, |_, _context| async { Ok::<_, SessionError>(()) })
        .await
        .unwrap();
}

#[test]
#[test_r::timeout("15s")]
async fn slot_tombstone_persists_without_cancelling_other_slots() {
    for pending_output in [false, true] {
        let (producer, streams, reader, handle) = backpressured_session_input().await;
        let slot = if pending_output { "$result" } else { "input" };
        for first in [true, false] {
            let session = streams.clone();
            let stream = (!pending_output).then(|| (handle.clone(), SessionStreamRole::Input));
            let before = streams.oplog.current_oplog_index().await;
            let changed = producer
                .run_admitted(None, 0, true, move |_, admission| async move {
                    let lock = session.producer.session_lock(&session.session_key);
                    let guard = lock.lock_owned().await;
                    session
                        .tombstone_slot_owned(&admission, slot.into(), stream, guard)
                        .await
                })
                .await
                .unwrap();
            assert_eq!(changed, first);
            if !first {
                assert_eq!(streams.oplog.current_oplog_index().await, before);
            }
        }
        assert_eq!(
            producer
                .input_high_water(handle.stream_id)
                .await
                .unwrap()
                .unwrap()
                .terminal,
            !pending_output
        );
        let oplog = streams.oplog.clone();
        let key = streams.session_key.clone();
        drop(reader);
        drop(streams);
        drop(producer);
        let identity = identity();
        let recovered_producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let recovered = StreamSession::new(
            recovered_producer,
            oplog,
            StreamRegistrationInvocation::Local(key.idempotency_key),
            [],
        );
        let metadata = recovered.current_control_metadata().await.unwrap();
        assert_eq!(
            metadata.tombstoned_slots(),
            &HashMap::from([(
                slot.to_string(),
                if pending_output {
                    SessionStreamRole::Output
                } else {
                    SessionStreamRole::Input
                }
            )])
        );
        assert!(!metadata.cancellation_requested());
        assert_eq!(
            metadata.cancellation_intent_count(),
            usize::from(!pending_output)
        );
    }
}

#[test]
#[test_r::timeout("15s")]
async fn result_slot_tombstone_recovers_nonresident_result_mapping() {
    let (producer, streams, reader, input) = backpressured_session_input().await;
    drop(reader);
    let identity = identity();
    let output = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: vec![],
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let binding = producer
        .local_binding(19, &output, SessionStreamRole::Output)
        .await
        .unwrap();
    streams
        .oplog
        .add(OplogEntry::agent_invocation_returned(
            streams.session_key.idempotency_key,
            OplogPayload::Inline(Box::new(golem_common::model::oplog::ReturnedValue {
                value: vec![],
                stream_bindings: vec![binding.clone()],
            })),
            None,
            ComponentRevision::INITIAL,
        ))
        .await
        .unwrap();
    assert!(streams.mapping(19).is_none());
    let session = streams.clone();
    let output_for_delete = output.clone();
    producer
        .run_admitted(None, 0, true, move |_, admission| async move {
            let guard = session.session_lock.clone().lock_owned().await;
            session
                .tombstone_slot_owned(
                    &admission,
                    "$result".into(),
                    Some((output_for_delete, SessionStreamRole::Output)),
                    guard,
                )
                .await
        })
        .await
        .unwrap();
    assert_eq!(streams.binding(19), Some(binding));
    assert!(
        producer
            .input_high_water(output.stream_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
    );
    assert!(
        !producer
            .input_high_water(input.stream_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
    );
}

#[test]
async fn local_cancellation_recovery_does_not_wait_for_live_reader_capacity() {
    let (producer, streams, reader, handle) = backpressured_session_input().await;
    producer
        .append_session_record(
            None,
            StreamSessionRecord::ConsumerCancelIntent(StreamConsumerCancelIntentRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: StreamRegistrationInvocation::Local(
                    streams.session_key.idempotency_key,
                ),
                consumer_invocation: streams.consumer_invocation.idempotency_key,
                source: producer
                    .local_binding(7, &handle, SessionStreamRole::Input)
                    .await
                    .unwrap()
                    .source,
                epoch: 1,
                cancellation: consumer_cancellation(SessionStreamRole::Input, None),
            }),
        )
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(1),
        streams.reconcile_local_cancellation_intents(None),
    )
    .await
    .expect("recovery waited for a backpressured live reader")
    .unwrap();
    wait_for_terminal_commit(&producer, handle.stream_id).await;
    assert!(streams.session_lock.try_lock().is_ok());
    drop(reader);
}

#[test]
async fn local_cancellation_releases_session_lock_after_commit_before_live_publication() {
    let (producer, streams, mut reader, handle) = backpressured_session_input().await;
    let cancellation = tokio::spawn({
        let streams = streams.clone();
        async move {
            streams
                .cancel_stream(
                    7,
                    consumer_cancellation(
                        SessionStreamRole::Input,
                        Some("guest dropped its durable readable stream end".to_string()),
                    ),
                    None,
                )
                .await
        }
    });

    wait_for_terminal_commit(&producer, handle.stream_id).await;
    assert!(!cancellation.is_finished());
    let session_guard = tokio::time::timeout(Duration::from_secs(1), streams.session_lock.lock())
        .await
        .expect(
            "local cancellation must release session ownership after its terminal is committed",
        );
    drop(session_guard);

    assert_eq!(reader.next().await.unwrap().unwrap().producer_sequence, 0);
    cancellation.await.unwrap().unwrap();
    let terminal = reader.next().await.unwrap().unwrap();
    assert_eq!(terminal.producer_sequence, 1);
    assert!(matches!(
        terminal.payload,
        CommittedProducerStreamEventPayload::Terminal(StreamTerminal::ConsumerCancelled { .. })
    ));
    assert!(reader.next().await.unwrap().is_none());
}

#[test]
#[test_r::timeout("30s")]
async fn result_materialization_publishes_mappings_before_its_stream_terminal() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer.clone(),
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    let (publisher, endpoint) = test_output_stream_pair(4).unwrap();
    let root = SchemaType::stream(Some(SchemaType::u8()));
    let graph = SchemaGraph::anonymous(root.clone());
    let tasks = crate::worker::tasks::WorkerTasks::default();
    let mut outputs = crate::worker::tasks::NativeReconstructionTasks::new(&tasks).unwrap();
    streams
        .spawn_materialize_result(
            SchemaValue::Stream(SchemaValueStream::from_host_endpoint(endpoint)),
            &graph,
            &root,
            ComponentRevision::INITIAL,
            None,
            &outputs.spawner(),
        )
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert!(local_result(&streams).await.unwrap().is_some());
    let handle = producer
        .handle_for_coordinate(&StreamRegistrationCoordinate::Root {
            invocation_id: streams.session_key.clone(),
            root_kind: StreamRootKind::MethodResult,
            recursive_value_path: Vec::new(),
        })
        .await
        .unwrap()
        .unwrap();
    assert!(producer.terminal_event(&handle).await.unwrap().is_none());
    let mut finished = Box::pin(outputs.seal_and_drain());
    assert!(futures::poll!(&mut finished).is_pending());
    publisher.publish_item(SchemaValue::U8(73)).await.unwrap();
    publisher
        .publish_terminal_with_origin(
            StreamTerminalAuthor::Host,
            StreamTerminalOrigin::Control,
            StreamTerminal::Failed(StreamError::Interrupted("source closed".into())),
        )
        .await
        .unwrap();
    finished.await.unwrap();
    let terminal = producer.terminal_event(&handle).await.unwrap().unwrap();
    assert_eq!(terminal.producer_sequence, 1);
    assert_eq!(
        terminal.terminal_origin,
        Some(StreamTerminalOrigin::Control)
    );
    assert_eq!(
        terminal.payload,
        CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Failed(
            StreamError::Interrupted("source closed".into())
        ),)
    );
}

#[test]
async fn root_union_stream_coordinates_use_the_selected_branch_and_survive_reload() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    )
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
    let root = union_with_stream_in_second_branch();
    let graph = SchemaGraph::anonymous(root.clone());
    let path = vec![
        StreamValuePathStep::UnionBranch(1),
        StreamValuePathStep::RecordField(1),
    ];

    let (input_consumer, input_stream) =
        output_stream_pair(4, Arc::new(|| false), Box::pin(std::future::pending())).unwrap();
    streams
        .materialize_agent_input(
            &stream_union_value(input_stream),
            &graph,
            &root,
            ComponentRevision::INITIAL,
        )
        .await
        .unwrap();
    let input_coordinate = StreamRegistrationCoordinate::Root {
        invocation_id: identity.invocation.clone(),
        root_kind: StreamRootKind::MethodInput,
        recursive_value_path: path.clone(),
    };
    let input_handle = producer
        .handle_for_coordinate(&input_coordinate)
        .await
        .unwrap()
        .expect("the caller input stream must use union branch 1");
    drop(input_consumer);

    let (output_consumer, output_stream) =
        output_stream_pair(4, Arc::new(|| false), Box::pin(std::future::pending())).unwrap();
    drop(output_consumer);
    streams
        .materialize_result(
            stream_union_value(output_stream),
            &graph,
            &root,
            ComponentRevision::INITIAL,
        )
        .await
        .unwrap();
    let result_coordinate = StreamRegistrationCoordinate::Root {
        invocation_id: identity.invocation.clone(),
        root_kind: StreamRootKind::MethodResult,
        recursive_value_path: path,
    };
    let result_handle = producer
        .handle_for_coordinate(&result_coordinate)
        .await
        .unwrap()
        .expect("the callee result stream must use union branch 1");

    let reloaded = DurableStreamStore::load(
        oplog,
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        reloaded
            .handle_for_coordinate(&input_coordinate)
            .await
            .unwrap(),
        Some(input_handle)
    );
    assert_eq!(
        reloaded
            .handle_for_coordinate(&result_coordinate)
            .await
            .unwrap(),
        Some(result_handle)
    );
}

#[async_trait::async_trait]
#[golem_async_trait::region_simple]
impl DurableStreamConsumerJournal for RecordingConsumerJournal {
    async fn commit(&self) -> Result<(), SessionError> {
        self.oplog.commit(CommitLevel::Always).await.unwrap();
        self.commits.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn committed_finished_index(
        &self,
        _session: &StreamSessionKey,
    ) -> Result<Option<OplogIndex>, SessionError> {
        Ok(None)
    }
}

#[test]
async fn owned_tail_backlog_uses_source_history() {
    /*
    async fn owned_live_tail_journal_lag_counts_committed_source_events() {
        */
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog,
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let mut reader = DurableStreamReader::Owned {
        source_wait_wake: producer.source_wait_wake(&handle).await.unwrap(),
        reader: Box::new(producer.catch_up(handle.clone(), None).await.unwrap()),
        source: producer.clone(),
        handle: Box::new(handle.clone()),
        foreign_binding: false,
        next_journal_lag_sample: Instant::now(),
    };

    producer
        .write_items(
            None,
            handle.stream_id,
            0,
            StreamItemsPayload::PackedU8(vec![1, 2, 3]),
        )
        .await
        .unwrap();

    assert_eq!(reader.journal_lag_events(None).await.unwrap(), 3);
    let first = reader.next().await.unwrap().unwrap();
    assert_eq!(
        reader.journal_lag_events(Some(first.offset)).await.unwrap(),
        2
    );
}

#[test]
async fn attached_preexisting_journal_lag_counts_committed_source_events() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog,
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    producer
        .write_items(
            None,
            handle.stream_id,
            0,
            StreamItemsPayload::PackedU8(vec![1, 2, 3]),
        )
        .await
        .unwrap();
    let consumer_environment_id = EnvironmentId(Uuid::from_u128(41));
    let consumer = AgentId::from_parts(7, 1);
    let consumer_fingerprint = AgentFingerprint(Uuid::from_u128(43));
    let consumer_invocation = StreamInvocationId {
        callee_environment_id: consumer_environment_id,
        callee: consumer,
        callee_fingerprint: consumer_fingerprint,
        idempotency_key: uuid::Uuid::from_u128(402).into(),
    };
    let attachment = StreamAttachmentKey {
        attachment_id: AttachmentId::primary(
            consumer_environment_id,
            &consumer,
            &consumer_invocation.idempotency_key,
        )
        .unwrap(),
        stream_id: handle.stream_id,
        epoch: 1,
        session_key: consumer_invocation.clone(),
        producer_environment_id: identity.environment_id,
        producer: identity.agent_id,
        expected_producer_fingerprint: identity.fingerprint,
        consumer_environment_id,
        consumer,
        expected_consumer_fingerprint: consumer_fingerprint,
        consumer_invocation,
    };
    let now_millis = Timestamp::now_utc().to_millis();
    producer
        .prepare_attachment(attachment.clone(), now_millis)
        .await
        .unwrap();
    producer
        .activate_attachment(attachment.clone(), now_millis)
        .await
        .unwrap();
    let mut reader = DurableStreamReader::Attached(Box::new(AttachedDurableCatchUpReader {
        source: producer,
        attachment,
        handle,
        consumer_producer: None,
        after: None,
        buffered: VecDeque::new(),
        terminal: false,
        next_journal_lag_sample: Instant::now(),
    }));

    assert_eq!(reader.journal_lag_events(None).await.unwrap(), 3);
    let first = reader.next().await.unwrap().unwrap();
    assert_eq!(
        reader.journal_lag_events(Some(first.offset)).await.unwrap(),
        2
    );
}

async fn use_attached_lag_spy(
    consumer: &mut DurableInputProducer,
    producer: Arc<DurableStreamStore>,
    identity: &TestIdentity,
    handle: &DurableStreamHandle,
    source: Arc<LagRecordingSource>,
) {
    let attachment = StreamAttachmentKey {
        attachment_id: AttachmentId::primary(
            identity.environment_id,
            &identity.agent_id,
            &identity.invocation.idempotency_key,
        )
        .unwrap(),
        stream_id: handle.stream_id,
        epoch: 1,
        session_key: identity.invocation.clone(),
        producer_environment_id: identity.environment_id,
        producer: identity.agent_id,
        expected_producer_fingerprint: identity.fingerprint,
        consumer_environment_id: identity.environment_id,
        consumer: identity.agent_id,
        expected_consumer_fingerprint: identity.fingerprint,
        consumer_invocation: identity.invocation.clone(),
    };
    let now_millis = Timestamp::now_utc().to_millis();
    producer
        .prepare_attachment(attachment.clone(), now_millis)
        .await
        .unwrap();
    producer
        .activate_attachment(attachment.clone(), now_millis)
        .await
        .unwrap();
    consumer.input.reader = Some(DurableStreamReader::Attached(Box::new(
        AttachedDurableCatchUpReader {
            source,
            attachment,
            handle: handle.clone(),
            consumer_producer: None,
            after: None,
            buffered: VecDeque::new(),
            terminal: false,
            next_journal_lag_sample: Instant::now(),
        },
    )));
}

async fn receive_for_test(
    consumer: &mut DurableInputProducer,
) -> (CommittedProducerStreamEvent, bool, usize) {
    consumer.begin_receive();
    let mut read = consumer.pending.take().unwrap().await.unwrap();
    let queued_len = read.queued_events.len();
    consumer.input.complete_receive(&mut read);
    (read.event.unwrap(), read.journaled, queued_len)
}

#[test]
#[test_r::timeout("30s")]
async fn consumer_value_is_committed_before_delivery_and_replay_is_a_no_op() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    producer
        .write_items(
            None,
            handle.stream_id,
            0,
            StreamItemsPayload::Values(vec![
                ProtoSchemaValue::try_from(SchemaValue::Record {
                    fields: vec![SchemaValue::U64(7), SchemaValue::String("seven".into())],
                })
                .unwrap()
                .encode_to_vec(),
            ]),
        )
        .await
        .unwrap();

    let commits = Arc::new(AtomicU64::new(0));
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 1,
        handle: handle.clone(),
        role: SessionStreamRole::Input,
    };
    let binding = persist_local_mapping(
        &producer,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        &mapping,
    )
    .await;
    let streams = StreamSession::open(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [binding],
    )
    .await
    .unwrap()
    .with_consumer_journal(Arc::new(RecordingConsumerJournal {
        oplog,
        commits: commits.clone(),
    }));
    let plan = ProjectionPlan {
        source_schema: SchemaGraph::anonymous(SchemaType::record(vec![
            NamedFieldType {
                name: "a".into(),
                body: SchemaType::u64(),
                metadata: MetadataEnvelope::default(),
            },
            NamedFieldType {
                name: "b".into(),
                body: SchemaType::string(),
                metadata: MetadataEnvelope::default(),
            },
        ])),
        target_schema: SchemaGraph::anonymous(SchemaType::record(vec![
            NamedFieldType {
                name: "b".into(),
                body: SchemaType::string(),
                metadata: MetadataEnvelope::default(),
            },
            NamedFieldType {
                name: "a".into(),
                body: SchemaType::u64(),
                metadata: MetadataEnvelope::default(),
            },
        ])),
        nodes: vec![
            ProjectionNode::Record {
                fields: vec![
                    RecordFieldProjection {
                        target_name: "b".into(),
                        source_index: Some(1),
                        plan: Some(1),
                        default: None,
                    },
                    RecordFieldProjection {
                        target_name: "a".into(),
                        source_index: Some(0),
                        plan: Some(1),
                        default: None,
                    },
                ],
                discard: vec![],
            },
            ProjectionNode::Identity,
        ],
        root: 0,
    };
    let (drop_event_sink, _) = mpsc::unbounded_channel();
    let mut projection = ExecutorProjectionStreams {
        capacity: 2,
        runtime_teardown: Arc::new(|| false),
        drop_event_sink,
        durable_receives: None,
        body_trap: None,
    };
    let first = projection
        .project_stream(
            SchemaValueStream::from_host_endpoint(
                streams
                    .endpoint(handle.clone(), 0, SessionStreamRole::Input)
                    .await
                    .unwrap(),
            ),
            Some(plan.clone()),
        )
        .unwrap()
        .take_host_endpoint::<LiveStreamEndpoint>()
        .unwrap();
    let mut first = first.activate();
    let first_item = first.recv().await.unwrap();
    assert!(matches!(first_item.payload,
        LiveStreamEventPayload::Item(SchemaValue::Record { fields })
            if fields == vec![SchemaValue::String("seven".into()), SchemaValue::U64(7)]));
    assert_eq!(commits.load(Ordering::Relaxed), 1);

    let (admission, mut requests) = mpsc::unbounded_channel();
    projection.durable_receives = Some(admission);
    let replay_input = streams
        .endpoint(handle, 0, SessionStreamRole::Input)
        .await
        .unwrap();
    let item_position = Some((replay_input.reader_id.clone().await.unwrap(), 0));
    assert_eq!(first_item.durable_item_position, item_position);
    assert!(
        replay_input.reader.is_none(),
        "a recorded nonterminal prefix must not eagerly reopen its source"
    );
    let replay = projection
        .project_stream(
            SchemaValueStream::from_host_endpoint(replay_input),
            Some(plan),
        )
        .unwrap()
        .take_host_endpoint::<LiveStreamEndpoint>()
        .unwrap();
    let mut replay = replay.activate();
    let request = requests.recv().await.unwrap();
    assert!(!request.opens_source);
    assert_eq!(request.ordinal, 0);
    let (guard, live_calls) = receive_guard_counts();
    assert!(request.result.send(Ok(guard)).is_ok());
    let replay_item = replay.recv().await.unwrap();
    assert_eq!(replay_item.durable_item_position, item_position);
    assert!(matches!(replay_item.payload,
        LiveStreamEventPayload::Item(SchemaValue::Record { fields })
            if fields == vec![SchemaValue::String("seven".into()), SchemaValue::U64(7)]));
    assert_eq!(live_calls.load(Ordering::Acquire), 0);
    let request = requests.recv().await.unwrap();
    assert!(request.opens_source);
    assert_eq!(request.ordinal, 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), replay.recv())
            .await
            .is_err()
    );
    assert!(
        request
            .result
            .send(Err(WorkerExecutorError::unexpected_oplog_entry(
                OplogIndex::from_u64(1),
                "recorded stream observation",
                "completed entity replay cannot open a live source",
            )))
            .is_ok()
    );
    assert!(matches!(replay.recv().await.unwrap().payload,
        LiveStreamEventPayload::Terminal {
            authored_by: StreamTerminalAuthor::Host,
            terminal: StreamTerminal::Failed(StreamError::Trapped(message)),
        }
            if message.contains("completed entity replay cannot open a live source")));
    assert_eq!(commits.load(Ordering::Relaxed), 1);
}

#[test]
async fn cold_consumer_replays_nested_history_without_a_producer_connection() {
    let identity = identity();
    for terminal in [false, true] {
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let mut source = identity.invocation.clone();
        source.callee = crate::test_agent_id("unavailable-producer");
        source.callee_fingerprint = AgentFingerprint(Uuid::from_u128(501));
        let handle = |number| DurableStreamHandle {
            format_version: 1,
            stream_id: StreamId(Uuid::from_u128(number)),
            producer_environment_id: source.callee_environment_id,
            producer: source.callee,
            expected_producer_fingerprint: source.callee_fingerprint,
            producer_generation: OplogIndex::NONE,
            source_invocation: source.clone(),
            component_revision: ComponentRevision::INITIAL,
            element_schema_fingerprint: SchemaFingerprintV1([0; 32]),
        };
        let root = handle(502);
        let child = handle(503);
        let child_mapping = StreamSessionMappingRecord {
            transport_stream_id: 19,
            handle: child.clone(),
            role: SessionStreamRole::Input,
        };
        let mut readers = HashMap::new();
        for mapping in [StreamSessionMappingRecord {
            transport_stream_id: 7,
            handle: root.clone(),
            role: SessionStreamRole::Input,
        }] {
            producer
                .append_session_record(
                    None,
                    StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                        format_version: 1,
                        session_key: StreamRegistrationInvocation::Local(
                            identity.invocation.idempotency_key,
                        ),
                        mapping: StreamBindingRecord::foreign(&mapping),
                    }),
                )
                .await
                .unwrap();
            readers.insert(
                mapping.handle.stream_id,
                LocalStreamReaderId {
                    introducing_oplog_index: oplog.current_oplog_index().await,
                    binding_slot: 0,
                },
            );
        }
        let nested = ProtoSchemaValue {
            value: Some(schema_value::Value::StreamReference(
                SchemaValueStreamReference { stream_id: 0 },
            )),
        };
        let expected = ProtoSchemaValue::try_from(SchemaValue::U32(173))
            .unwrap()
            .encode_to_vec();
        for (stream_id, value, recursive_mappings) in [
            (root.stream_id, nested.encode_to_vec(), vec![child_mapping]),
            (child.stream_id, expected.clone(), vec![]),
        ] {
            producer
                .append_session_record(
                    None,
                    StreamSessionRecord::ConsumerItemValue(StreamConsumerItemValueRecord {
                        format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                        observation: StreamConsumerObservation::Host,
                        reobserves: None,
                        session_key: StreamRegistrationInvocation::Local(
                            identity.invocation.idempotency_key,
                        ),
                        reader_id: readers[&stream_id],
                        source_offset: StreamOffset::new(OplogIndex::from_u64(31), 0),
                        consumer_read_ordinal: 0,
                        value,
                        packed_u8: false,
                        recursive_mappings: recursive_mappings
                            .iter()
                            .map(StreamBindingRecord::foreign)
                            .collect(),
                    }),
                )
                .await
                .unwrap();
            if stream_id == root.stream_id {
                readers.insert(
                    child.stream_id,
                    LocalStreamReaderId {
                        introducing_oplog_index: oplog.current_oplog_index().await,
                        binding_slot: 0,
                    },
                );
            }
        }
        if terminal {
            producer
                .append_session_record(
                    None,
                    StreamSessionRecord::ConsumerTerminal(StreamConsumerTerminalRecord {
                        format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                        observation: StreamConsumerObservation::Host,
                        reobserves: None,
                        session_key: StreamRegistrationInvocation::Local(
                            identity.invocation.idempotency_key,
                        ),
                        reader_id: readers[&child.stream_id],
                        source_offset: StreamOffset::new(OplogIndex::from_u64(37), 0),
                        consumer_read_ordinal: 1,
                        authored_by: StreamTerminalAuthor::Guest,
                        terminal: StreamTerminal::Finished,
                    }),
                )
                .await
                .unwrap();
        }
        let horizon = oplog.current_oplog_index().await;
        drop(producer);
        let recovered = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        // No RPC, authorization context, active attachment, or consumer commit hook is installed.
        let streams = StreamSession::new(
            recovered,
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [],
        );
        streams.recover_session_mappings().await.unwrap();
        let mut root_endpoint = streams
            .endpoint(root, 0, SessionStreamRole::Input)
            .await
            .unwrap();
        let mut root_read = root_endpoint.receive(None, None).await.unwrap();
        assert!(root_read.journaled);
        assert!(root_read.reader.is_none());
        let mut child_endpoint = root_read.endpoints.remove(&0).unwrap();
        let mut child_read = child_endpoint.receive(None, None).await.unwrap();
        assert!(child_read.journaled);
        assert!(child_read.reader.is_none());
        assert_eq!(
            child_read.event.as_ref().unwrap().payload,
            CommittedProducerStreamEventPayload::Value(expected)
        );
        child_endpoint.complete_receive(&mut child_read);
        if terminal {
            let end = child_endpoint.receive(None, None).await.unwrap();
            assert!(end.journaled);
            assert!(end.reader.is_none());
            assert_eq!(
                end.event.unwrap().payload,
                CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Finished)
            );
        } else {
            assert!(
                child_endpoint.receive(None, None).await.is_err(),
                "continuing beyond the recorded prefix requires a source connection"
            );
        }
        assert_eq!(oplog.current_oplog_index().await, horizon);
    }
}

#[test]
async fn cold_replay_keeps_two_readers_of_one_source_independent() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let store = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let mut source = identity.invocation.clone();
    source.callee = crate::test_agent_id("offline-source");
    source.callee_fingerprint = AgentFingerprint(Uuid::from_u128(601));
    let handle = DurableStreamHandle {
        format_version: 1,
        stream_id: StreamId(Uuid::from_u128(602)),
        producer_environment_id: source.callee_environment_id,
        producer: source.callee,
        expected_producer_fingerprint: source.callee_fingerprint,
        producer_generation: OplogIndex::NONE,
        source_invocation: source,
        component_revision: ComponentRevision::INITIAL,
        element_schema_fingerprint: SchemaFingerprintV1([0; 32]),
    };
    let mut readers = Vec::new();
    let mut mappings = Vec::new();
    for transport_stream_id in [7, 8] {
        let mapping = StreamSessionMappingRecord {
            transport_stream_id,
            handle: handle.clone(),
            role: SessionStreamRole::Input,
        };
        store
            .append_session_record(
                None,
                StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                    format_version: 1,
                    session_key: StreamRegistrationInvocation::Local(
                        identity.invocation.idempotency_key,
                    ),
                    mapping: StreamBindingRecord::foreign(&mapping),
                }),
            )
            .await
            .unwrap();
        readers.push(LocalStreamReaderId {
            introducing_oplog_index: oplog.current_oplog_index().await,
            binding_slot: 0,
        });
        mappings.push(mapping);
    }
    for (reader_id, values) in [(readers[0], vec![11]), (readers[1], vec![11, 22])] {
        for (ordinal, value) in values.into_iter().enumerate() {
            store
                .append_session_record(
                    None,
                    StreamSessionRecord::ConsumerItemValue(StreamConsumerItemValueRecord {
                        reobserves: None,
                        format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                        observation: StreamConsumerObservation::Host,
                        session_key: StreamRegistrationInvocation::Local(
                            identity.invocation.idempotency_key,
                        ),
                        reader_id,
                        source_offset: StreamOffset::new(
                            OplogIndex::from_u64(40 + ordinal as u64),
                            0,
                        ),
                        consumer_read_ordinal: ordinal as u64,
                        value: vec![value],
                        packed_u8: false,
                        recursive_mappings: vec![],
                    }),
                )
                .await
                .unwrap();
        }
    }
    store
        .append_session_record(
            None,
            StreamSessionRecord::ConsumerTerminal(StreamConsumerTerminalRecord {
                format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                observation: StreamConsumerObservation::Host,
                reobserves: None,
                session_key: StreamRegistrationInvocation::Local(
                    identity.invocation.idempotency_key,
                ),
                reader_id: readers[1],
                source_offset: StreamOffset::new(OplogIndex::from_u64(42), 0),
                consumer_read_ordinal: 2,
                authored_by: StreamTerminalAuthor::Guest,
                terminal: StreamTerminal::Finished,
            }),
        )
        .await
        .unwrap();
    let horizon = oplog.current_oplog_index().await;
    drop(store);
    let cold = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let session = StreamSession::new(
        cold,
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    for mapping in &mappings {
        session.insert_mapping(mapping.clone()).unwrap();
    }
    let first = session.consumer_history(readers[0]).await.unwrap();
    let second = session.consumer_history(readers[1]).await.unwrap();
    assert_eq!(first.events.len(), 1);
    assert_eq!(second.events.len(), 3);
    assert_eq!(
        first
            .events
            .iter()
            .map(|event| (event.payload.clone(), event.offset))
            .collect::<Vec<_>>(),
        vec![(
            CommittedProducerStreamEventPayload::Value(vec![11]),
            StreamOffset::new(OplogIndex::from_u64(40), 0),
        ),]
    );
    assert_eq!(
        second
            .events
            .iter()
            .map(|event| (event.payload.clone(), event.offset))
            .collect::<Vec<_>>(),
        vec![
            (
                CommittedProducerStreamEventPayload::Value(vec![11]),
                StreamOffset::new(OplogIndex::from_u64(40), 0),
            ),
            (
                CommittedProducerStreamEventPayload::Value(vec![22]),
                StreamOffset::new(OplogIndex::from_u64(41), 0),
            ),
            (
                CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Finished),
                StreamOffset::new(OplogIndex::from_u64(42), 0),
            ),
        ]
    );
    assert_eq!(
        (first.after, first.terminal),
        (Some(StreamOffset::new(OplogIndex::from_u64(40), 0)), false)
    );
    assert_eq!(
        (second.after, second.terminal),
        (Some(StreamOffset::new(OplogIndex::from_u64(42), 0)), true)
    );
    let first_endpoint = session
        .endpoint_for_mapping(mappings[0].clone(), 0)
        .await
        .unwrap();
    let second_endpoint = session
        .endpoint_for_mapping(mappings[1].clone(), 0)
        .await
        .unwrap();
    assert_eq!(first_endpoint.journal.len(), 1);
    assert_eq!(second_endpoint.journal.len(), 3);
    assert_eq!(oplog.current_oplog_index().await, horizon);
}

#[test]
async fn consumer_journal_lag_sampling_is_deadline_gated_and_failure_is_throttled() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    for value in 0..8 {
        producer
            .write_items(
                None,
                handle.stream_id,
                u64::from(value),
                StreamItemsPayload::Values(vec![
                    ProtoSchemaValue::try_from(SchemaValue::U32(value))
                        .unwrap()
                        .encode_to_vec(),
                ]),
            )
            .await
            .unwrap();
    }
    let commits = Arc::new(AtomicU64::new(0));
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 1,
        handle: handle.clone(),
        role: SessionStreamRole::Input,
    };
    persist_mapping(
        &producer,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        &mapping,
    )
    .await;
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [mapping],
    )
    .with_consumer_journal(Arc::new(RecordingConsumerJournal {
        oplog,
        commits: commits.clone(),
    }));
    let mut consumer = DurableInputProducer::new(
        streams
            .endpoint(handle.clone(), 0, SessionStreamRole::Input)
            .await
            .unwrap(),
    );
    let source = LagRecordingSource::new(producer.clone(), 0);
    use_attached_lag_spy(&mut consumer, producer, &identity, &handle, source.clone()).await;
    *consumer
        .input
        .reader
        .as_mut()
        .unwrap()
        .journal_lag_sample_deadline() = Instant::now() + Duration::from_secs(60);

    for expected_commits in 1..=5 {
        let (_, journaled, _) = receive_for_test(&mut consumer).await;
        assert!(!journaled);
        assert_eq!(commits.load(Ordering::Relaxed), expected_commits);
    }
    assert!(source.calls.lock().await.is_empty());

    *consumer
        .input
        .reader
        .as_mut()
        .unwrap()
        .journal_lag_sample_deadline() = Instant::now() - Duration::from_millis(1);
    let (sampled, journaled, _) = receive_for_test(&mut consumer).await;
    assert!(!journaled);
    assert_eq!(commits.load(Ordering::Relaxed), 6);
    assert_eq!(
        source.calls.lock().await.as_slice(),
        &[(Some(sampled.offset), Ok(2))]
    );

    source.failures_remaining.store(1, Ordering::Relaxed);
    let before_attempt = Instant::now();
    *consumer
        .input
        .reader
        .as_mut()
        .unwrap()
        .journal_lag_sample_deadline() = Instant::now() - Duration::from_millis(1);
    let (_, journaled, _) = receive_for_test(&mut consumer).await;
    assert!(!journaled);
    assert_eq!(commits.load(Ordering::Relaxed), 7);
    assert_eq!(source.calls.lock().await.len(), 2);
    assert!(source.calls.lock().await[1].1.is_err());
    assert!(
        before_attempt
            < *consumer
                .input
                .reader
                .as_mut()
                .unwrap()
                .journal_lag_sample_deadline()
    );
    *consumer
        .input
        .reader
        .as_mut()
        .unwrap()
        .journal_lag_sample_deadline() = Instant::now() + Duration::from_secs(60);
    let (_, journaled, _) = receive_for_test(&mut consumer).await;
    assert!(!journaled);
    assert_eq!(commits.load(Ordering::Relaxed), 8);
    assert_eq!(source.calls.lock().await.len(), 2);
}

#[test]
async fn packed_consumer_samples_after_final_queued_offset_and_terminal_forces_sampling() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let bytes = (0..4096).map(|value| value as u8).collect::<Vec<_>>();
    producer
        .write_items(
            None,
            handle.stream_id,
            0,
            StreamItemsPayload::PackedU8(bytes.clone()),
        )
        .await
        .unwrap();
    producer
        .end(
            None,
            handle.stream_id,
            bytes.len() as u64,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();

    let commits = Arc::new(AtomicU64::new(0));
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 1,
        handle: handle.clone(),
        role: SessionStreamRole::Input,
    };
    persist_mapping(
        &producer,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        &mapping,
    )
    .await;
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [mapping],
    )
    .with_consumer_journal(Arc::new(RecordingConsumerJournal {
        oplog,
        commits: commits.clone(),
    }));
    let mut consumer = DurableInputProducer::new(
        streams
            .endpoint(handle.clone(), 0, SessionStreamRole::Input)
            .await
            .unwrap(),
    );
    let source = LagRecordingSource::new(producer.clone(), 0);
    use_attached_lag_spy(&mut consumer, producer, &identity, &handle, source.clone()).await;
    *consumer
        .input
        .reader
        .as_mut()
        .unwrap()
        .journal_lag_sample_deadline() = Instant::now() - Duration::from_millis(1);

    let (first, journaled, queued) = receive_for_test(&mut consumer).await;
    assert!(!journaled);
    assert_eq!(queued, bytes.len() - 1);
    assert_eq!(commits.load(Ordering::Relaxed), 1);
    {
        let calls = source.calls.lock().await;
        assert_eq!(calls.len(), 1);
        let (sampled_after, lag) = calls[0];
        assert_eq!(
            sampled_after,
            Some(StreamOffset::new(
                first.offset.producer_oplog_index(),
                bytes.len() as u32 - 1
            ))
        );
        assert_eq!(lag, Ok(1));
    }

    for _ in 1..bytes.len() {
        let (_, journaled, _) = receive_for_test(&mut consumer).await;
        assert!(journaled);
    }
    assert_eq!(commits.load(Ordering::Relaxed), 1);
    assert_eq!(source.calls.lock().await.len(), 1);

    *consumer
        .input
        .reader
        .as_mut()
        .unwrap()
        .journal_lag_sample_deadline() = Instant::now() + Duration::from_secs(60);
    let (terminal, journaled, _) = receive_for_test(&mut consumer).await;
    assert!(terminal.is_terminal());
    assert!(!journaled);
    assert_eq!(commits.load(Ordering::Relaxed), 2);
    let calls = source.calls.lock().await;
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1], (Some(terminal.offset), Ok(0)));
}

#[test]
#[test_r::timeout("30s")]
async fn guest_byte_journal_covers_only_observed_bytes_after_reconstruction() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: vec![],
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 1,
        handle: handle.clone(),
        role: SessionStreamRole::Input,
    };
    persist_local_mapping(
        &producer,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        &mapping,
    )
    .await;
    let streams = open_local_session(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [mapping],
    )
    .await;
    producer
        .write_items(
            None,
            handle.stream_id,
            0,
            StreamItemsPayload::PackedU8(vec![17, 23, 91, 44, 60]),
        )
        .await
        .unwrap();
    let mut endpoint = streams
        .endpoint(handle.clone(), 0, SessionStreamRole::Input)
        .await
        .unwrap();
    let before = oplog.current_oplog_index().await;
    let guest = StreamConsumerObservation::Guest {
        parent_start_index: None,
        invocation: None,
    };
    let unread = endpoint
        .receive_observed(None, None, guest.clone(), 3)
        .await
        .unwrap();
    assert_eq!(unread.guest_bytes.as_deref(), Some(&[17, 23, 91][..]));
    assert!(
        unread.queued_events.is_empty(),
        "guest reads must not journal the entire producer batch"
    );
    assert_eq!(
        oplog.current_oplog_index().await,
        before,
        "host take is not guest observation"
    );
    let unread_offset = unread.event.as_ref().unwrap().offset;
    drop(unread);
    drop(endpoint);

    let mut endpoint = streams
        .endpoint(handle.clone(), 0, SessionStreamRole::Input)
        .await
        .unwrap();
    let mut read = endpoint
        .receive_observed(None, None, guest.clone(), 3)
        .await
        .unwrap();
    assert_eq!(
        read.event.as_ref().unwrap().offset,
        unread_offset,
        "unobserved data is re-read by offset"
    );
    endpoint.complete_receive(&mut read);
    let observation = read.observation.take().unwrap();
    let replay = ReplayState::new_for_owner(
        None,
        OwnedAgentId {
            environment_id: identity.environment_id,
            agent_id: identity.agent_id,
        },
        oplog.clone(),
        golem_common::model::regions::DeletedRegions::default(),
        None,
        crate::durable_host::tool::operation::OwnerToolOperations::new(),
        oplog.current_oplog_index().await,
        None,
        false,
        crate::durable_host::replay_state::ReplayOverlap::SERIAL,
    )
    .await
    .unwrap();
    let (result, receiver) = oneshot::channel();
    let (cleanup_sink, mut cleanup) = mpsc::unbounded_channel();
    let live_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let settled = PrepareInputObservation {
        observation,
        recorded_delivery: RecordedDelivery::default(),
        streams: streams.clone(),
        replay: replay.clone(),
        guest_order: None,
        runtime: None,
        activity: crate::durable_host::tail_work::TailWorkTracker::new().activity(),
        incomplete_body: None,
        result,
        runtime_teardown: Arc::new(|| false),
        cleanup_sink: cleanup_sink.clone(),
        trap_context: DurableCallTrapContext {
            retry_from: OplogIndex::INITIAL,
        },
        live_call_permit: LiveCallPermit::new(live_calls.clone()),
    }
    .prepare()
    .await
    .unwrap();
    assert_eq!(oplog.current_oplog_index().await, before);
    let observer = receiver.await.unwrap().unwrap();
    observer(TerminalConsumption::Delivered).unwrap();
    assert_eq!(
        oplog.current_oplog_index().await,
        before.next(),
        "the observer reserves exactly one entry synchronously"
    );
    let DropEvent::AwaitCompletionMarker {
        mut receipt,
        live_call_permit,
        ..
    } = cleanup.recv().await.unwrap()
    else {
        panic!("observation durability must be joined by cleanup");
    };
    crate::durable_host::concurrent::await_marker_receipt(receipt.as_mut().unwrap())
        .await
        .unwrap();
    settled.await.unwrap();
    drop(live_call_permit);
    assert_eq!(live_calls.load(Ordering::Acquire), 0);
    let StreamSessionRecord::ConsumerItemValue(record) =
        streams.session_record_at(before.next()).await.unwrap()
    else {
        panic!("expected one observed byte slice");
    };
    assert_eq!(record.value, vec![17, 23, 91]);
    assert_eq!(record.source_offset, unread_offset);
    assert_eq!(record.observation, guest.clone());
    let mut recovered = streams
        .endpoint(handle, 0, SessionStreamRole::Input)
        .await
        .unwrap();
    let original = Arc::downgrade(&recovered.observations[&0].original);
    let mut recorded = recovered
        .receive_observed(None, None, guest.clone(), 3)
        .await
        .unwrap();
    assert_eq!(
        recorded
            .observation
            .as_ref()
            .unwrap()
            .recorded
            .as_ref()
            .map(|recorded| recorded.original_index),
        Some(before.next())
    );
    assert_eq!(recorded.guest_bytes.as_deref(), Some(&[17, 23, 91][..]));
    recovered.complete_receive(&mut recorded);
    let recovered_replay = ReplayState::new_for_owner(
        None,
        OwnedAgentId {
            environment_id: identity.environment_id,
            agent_id: identity.agent_id,
        },
        oplog.clone(),
        golem_common::model::regions::DeletedRegions::default(),
        None,
        crate::durable_host::tool::operation::OwnerToolOperations::new(),
        oplog.current_oplog_index().await,
        None,
        false,
        crate::durable_host::replay_state::ReplayOverlap::SERIAL,
    )
    .await
    .unwrap();
    let (result, receiver) = oneshot::channel();
    let reads_before_prepare = oplog.point_read_count();
    let settled = PrepareInputObservation {
        observation: recorded.observation.take().unwrap(),
        recorded_delivery: RecordedDelivery::default(),
        streams: streams.clone(),
        replay: recovered_replay,
        guest_order: None,
        runtime: None,
        activity: crate::durable_host::tail_work::TailWorkTracker::new().activity(),
        incomplete_body: None,
        result,
        runtime_teardown: Arc::new(|| false),
        cleanup_sink: cleanup_sink.clone(),
        trap_context: DurableCallTrapContext {
            retry_from: OplogIndex::INITIAL,
        },
        live_call_permit: LiveCallPermit::new(live_calls.clone()),
    }
    .prepare()
    .await
    .unwrap();
    assert_eq!(
        oplog.point_read_count(),
        reads_before_prepare,
        "preparing reconstructed packed input must use its cached original"
    );
    receiver.await.unwrap().unwrap()(TerminalConsumption::Delivered).unwrap();
    let _ = settled.await;
    drop(recorded);
    assert!(
        original.upgrade().is_none(),
        "consumed packed history must release its payload before the endpoint drops"
    );
    let mut remainder = recovered
        .receive_observed(None, None, guest, 3)
        .await
        .unwrap();
    assert_eq!(remainder.guest_bytes.as_deref(), Some(&[44, 60][..]));
    assert_eq!(remainder.event.as_ref().unwrap().offset.sub_index(), 3);
    assert_eq!(
        oplog.current_oplog_index().await,
        before.next(),
        "unobserved remainder has no journal entry"
    );
    recovered.complete_receive(&mut remainder);
    assert_eq!(recovered.consumer_read_ordinal, 5);
    let (result, receiver) = oneshot::channel();
    let settled = PrepareInputObservation {
        observation: remainder.observation.take().unwrap(),
        recorded_delivery: RecordedDelivery::default(),
        streams: streams.clone(),
        replay,
        guest_order: None,
        runtime: None,
        activity: crate::durable_host::tail_work::TailWorkTracker::new().activity(),
        incomplete_body: None,
        result,
        runtime_teardown: Arc::new(|| false),
        cleanup_sink,
        trap_context: DurableCallTrapContext {
            retry_from: OplogIndex::INITIAL,
        },
        live_call_permit: LiveCallPermit::new(live_calls),
    }
    .prepare()
    .await
    .unwrap();
    receiver.await.unwrap().unwrap()(TerminalConsumption::Delivered).unwrap();
    settled.await.unwrap();
    assert_eq!(oplog.current_oplog_index().await, before.next().next());
    let StreamSessionRecord::ConsumerItemValue(record) = streams
        .session_record_at(before.next().next())
        .await
        .unwrap()
    else {
        panic!("expected one observed remainder slice");
    };
    assert_eq!(record.value, vec![44, 60]);
    assert_eq!(record.source_offset.sub_index(), 3);
    assert_eq!(record.consumer_read_ordinal, 3);
}

#[test]
async fn consumer_history_recovers_interleaved_records_across_oplog_windows() {
    let (streams, input) = external_inline_source_for_test().await;
    let handle = input.input.handle.clone();
    let binding = streams.binding(input.input.transport_stream_id).unwrap();
    let reader_id = input.input.reader_id.clone().await.unwrap();
    for ordinal in 0..1100_u64 {
        // A long gap must not make a batch span an unbounded number of unrelated entries.
        let gap = if ordinal == 1099 { 2050 } else { 1 };
        for _ in 0..gap {
            streams
                .oplog
                .add(OplogEntry::grow_memory(17))
                .await
                .unwrap();
        }
        let record = StreamSessionRecord::ConsumerItemValue(StreamConsumerItemValueRecord {
            format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
            observation: StreamConsumerObservation::Host,
            reobserves: None,
            session_key: streams.session_reference.clone(),
            reader_id,
            source_offset: StreamOffset::new(OplogIndex::from_u64(23), ordinal as u32),
            consumer_read_ordinal: ordinal,
            value: vec![(ordinal % 251) as u8],
            packed_u8: true,
            recursive_mappings: vec![],
        });
        streams
            .producer
            .append_session_record(None, record)
            .await
            .unwrap();
    }
    streams.oplog.commit(CommitLevel::Always).await.unwrap();
    drop(input);

    let producer = DurableStreamStore::load(
        streams.oplog.clone(),
        handle.producer_environment_id,
        handle.producer,
        handle.expected_producer_fingerprint,
        None,
    )
    .await
    .unwrap();
    let resumed = StreamSession::open(
        producer,
        streams.oplog.clone(),
        streams.session_reference.clone(),
        [binding],
    )
    .await
    .unwrap();
    let mut replay = DurableInputProducer::new(
        resumed
            .endpoint(handle, 0, SessionStreamRole::Input)
            .await
            .unwrap(),
    );
    for ordinal in 0..1100 {
        assert!(
            matches!(
                replay.receive_value(None).await.unwrap(),
                Some(DurableInputEvent::Item(SchemaValue::U8(byte), ..))
                    if byte == (ordinal % 251) as u8
            ),
            "wrong byte at ordinal {ordinal} after reconstruction"
        );
    }
}

#[test]
async fn consumer_history_batches_dense_records_without_amplifying_sparse_reads() {
    for (positions, expected_reads) in [
        (
            (20..1120).collect::<Vec<u64>>(),
            vec![(20, 1024), (1044, 76)],
        ),
        (
            (0..8).map(|ordinal| 20 + ordinal * 2048).collect(),
            vec![
                (20, 1),
                (2068, 1),
                (4116, 1),
                (6164, 1),
                (8212, 1),
                (10260, 1),
                (12308, 1),
                (14356, 1),
            ],
        ),
        (
            vec![20, 21, 24, 25, 26, 32, 2080, 2081],
            vec![(20, 2), (24, 3), (32, 1), (2080, 2)],
        ),
    ] {
        let identity = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let handle = producer
            .register(
                None,
                registration(
                    &identity,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: identity.invocation.clone(),
                        root_kind: StreamRootKind::MethodInput,
                        recursive_value_path: vec![],
                    },
                    StreamSourceKind::ExternalInlineInput,
                ),
            )
            .await
            .unwrap()
            .value;
        let key = StreamRegistrationInvocation::Local(identity.invocation.idempotency_key);
        let binding = persist_local_mapping(
            &producer,
            key.clone(),
            &StreamSessionMappingRecord {
                transport_stream_id: 1,
                handle,
                role: SessionStreamRole::Input,
            },
        )
        .await;
        let streams = StreamSession::open(producer, oplog.clone(), key, [binding.clone()])
            .await
            .unwrap();
        let reader_id = streams
            .current_control_metadata()
            .await
            .unwrap()
            .reader_id(&binding)
            .unwrap();
        let item_count = positions.len() as u64;
        for (ordinal, position) in positions.into_iter().enumerate() {
            let ordinal = ordinal as u64;
            while oplog.current_oplog_index().await.next().as_u64() < position {
                oplog.add(OplogEntry::grow_memory(17)).await.unwrap();
            }
            streams
                .producer
                .append_session_record(
                    None,
                    StreamSessionRecord::ConsumerItemValue(StreamConsumerItemValueRecord {
                        format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                        observation: StreamConsumerObservation::Host,
                        reobserves: None,
                        session_key: streams.session_reference.clone(),
                        reader_id,
                        source_offset: StreamOffset::new(OplogIndex::from_u64(23), ordinal as u32),
                        consumer_read_ordinal: ordinal,
                        value: vec![(ordinal % 251) as u8],
                        packed_u8: true,
                        recursive_mappings: vec![],
                    }),
                )
                .await
                .unwrap();
            assert_eq!(oplog.current_oplog_index().await.as_u64(), position);
        }
        drop(streams.current_control_metadata().await.unwrap());
        oplog.take_read_ranges();
        streams.consumer_history_positions(reader_id).await.unwrap();
        let scan = oplog.take_read_ranges();

        let history = streams.consumer_history(reader_id).await.unwrap();
        let reads = oplog.take_read_ranges();
        assert!(
            reads.starts_with(&scan),
            "the index catch-up reads are unchanged"
        );
        let journal_reads = &reads[scan.len()..];
        assert_eq!(
            journal_reads,
            expected_reads
                .into_iter()
                .map(|(index, count)| (OplogIndex::from_u64(index), count))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            journal_reads.iter().map(|(_, count)| count).sum::<u64>(),
            item_count,
            "no unrelated entries are fetched"
        );
        assert!(journal_reads.iter().all(|(_, count)| *count <= 1024));
        let bytes = history
            .events
            .into_iter()
            .map(|event| match event.payload {
                CommittedProducerStreamEventPayload::PackedU8(byte) => byte,
                other => panic!("expected a packed byte, got {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            bytes,
            (0..item_count)
                .map(|ordinal| (ordinal % 251) as u8)
                .collect::<Vec<_>>()
        );
    }
}

#[test]
async fn packed_u8_consumer_values_share_one_durable_journal_record() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let bytes = (0..2048).map(|value| value as u8).collect::<Vec<_>>();

    let commits = Arc::new(AtomicU64::new(0));
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 1,
        handle: handle.clone(),
        role: SessionStreamRole::Input,
    };
    let binding = persist_local_mapping(
        &producer,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        &mapping,
    )
    .await;
    let streams = StreamSession::open(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [binding],
    )
    .await
    .unwrap()
    .with_consumer_journal(Arc::new(RecordingConsumerJournal {
        oplog: oplog.clone(),
        commits: commits.clone(),
    }));
    let mut consumer = DurableInputProducer::new(
        streams
            .endpoint(handle.clone(), 0, SessionStreamRole::Input)
            .await
            .unwrap(),
    );
    consumer.begin_receive();
    let (write_result, receive_result) = tokio::join!(
        producer.write_items(
            None,
            handle.stream_id,
            0,
            StreamItemsPayload::PackedU8(bytes.clone()),
        ),
        consumer.pending.take().unwrap(),
    );
    write_result.unwrap();
    let read = receive_result.unwrap();
    assert!(!read.journaled);
    assert!(matches!(
        read.event.unwrap().payload,
        CommittedProducerStreamEventPayload::PackedU8(0)
    ));
    assert_eq!(read.queued_events.len(), bytes.len() - 1);
    assert!(read.queued_events.iter().all(|event| matches!(
        &event.payload,
        CommittedProducerStreamEventPayload::PackedU8(_)
    )));
    assert_eq!(commits.load(Ordering::Relaxed), 1);

    let reader_id = streams
        .current_control_metadata()
        .await
        .unwrap()
        .reader_id(
            &local_binding(
                &producer,
                &StreamSessionMappingRecord {
                    transport_stream_id: 1,
                    handle: handle.clone(),
                    role: SessionStreamRole::Input,
                },
            )
            .await,
        )
        .unwrap();
    let history = streams.consumer_history(reader_id).await.unwrap();
    assert_eq!(history.events.len(), bytes.len());
    assert!(!history.terminal);
    assert_eq!(
        history
            .events
            .into_iter()
            .map(|event| match event.payload {
                CommittedProducerStreamEventPayload::PackedU8(byte) => byte,
                other => panic!("expected packed-u8 history, got {other:?}"),
            })
            .collect::<Vec<_>>(),
        bytes
    );

    let reloaded = DurableStreamStore::load(
        oplog,
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    reloaded
        .append_session_record(
            None,
            StreamSessionRecord::ConsumerTerminal(StreamConsumerTerminalRecord {
                reobserves: None,
                format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                observation: StreamConsumerObservation::Host,
                session_key: StreamRegistrationInvocation::Local(
                    identity.invocation.idempotency_key,
                ),
                reader_id,
                source_offset: StreamOffset::new(OplogIndex::from_u64(100), 0),
                consumer_read_ordinal: 2048,
                authored_by: StreamTerminalAuthor::Guest,
                terminal: StreamTerminal::Finished,
            }),
        )
        .await
        .expect("reloading must advance the consumer ordinal by every packed byte");
}

#[test]
async fn dropping_unfinished_input_producer_cancels_the_durable_source_after_cleanup_drain() {
    check_dropped_input_cancellation(DroppedInput::Producer).await;
}

#[test]
async fn dropping_unread_input_resource_cancels_the_durable_source_after_cleanup_drain() {
    check_dropped_input_cancellation(DroppedInput::UnreadResource).await;
}

/// A host that rejects a value with an owned stream, such as the request of a forged divergence,
/// disposes of the stream as a guest drop does.
#[test]
async fn a_rejected_unread_input_handle_cancels_the_durable_source_after_cleanup_drain() {
    check_dropped_input_cancellation(DroppedInput::RejectedHandle).await;
}

#[test]
#[test_r::timeout("30s")]
async fn replay_input_disposal_recognizes_exact_source_terminals_without_cancel_intents() {
    use golem_schema::schema::{FromSchema, IntoTypedSchemaValue};

    for terminal in ["session-finished", "source-ended", "open"] {
        let identity = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let handle = producer
            .register(
                None,
                registration(
                    &identity,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: identity.invocation.clone(),
                        root_kind: StreamRootKind::MethodInput,
                        recursive_value_path: Vec::new(),
                    },
                    StreamSourceKind::AgentHostedInput,
                ),
            )
            .await
            .unwrap()
            .value;
        let key = StreamRegistrationInvocation::Local(identity.invocation.idempotency_key);
        let mapping = StreamSessionMappingRecord {
            transport_stream_id: 1,
            handle: handle.clone(),
            role: SessionStreamRole::Input,
        };
        let binding = persist_local_mapping(&producer, key.clone(), &mapping).await;
        let streams = StreamSession::open(producer.clone(), oplog.clone(), key, [binding.clone()])
            .await
            .unwrap()
            .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
        match terminal {
            "session-finished" => streams.complete().await.unwrap(),
            "source-ended" => {
                producer
                    .end_open(
                        None,
                        handle.stream_id,
                        StreamTerminalAuthor::Guest,
                        StreamTerminalOrigin::Source,
                        StreamTerminal::Finished,
                    )
                    .await
                    .unwrap();
            }
            "open" => {
                let mut unrelated = identity.invocation.clone();
                unrelated.idempotency_key = uuid::Uuid::from_u128(403).into();
                producer
                    .finish_session(
                        None,
                        unrelated,
                        None,
                        Ok(()),
                        StreamTerminalAuthor::Host,
                        StreamTerminal::ConsumerCancelled { details: None },
                    )
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            streams
                .current_control_metadata()
                .await
                .unwrap()
                .cancellation_intent(&binding.source)
                .is_none()
        );
        let before = oplog.current_oplog_index().await;
        let cancellation = DroppedDurableInput {
            streams,
            transport_stream_id: 1,
            consumer_read_ordinal: 0,
            direction: SessionStreamRole::Input,
            side: StreamEndpointSide::Consumer,
        };
        let boundary = cancellation.disposal_boundary().unwrap();
        assert_eq!(
            boundary,
            SerializableToolAdmissionRefusal::BeforeDurableInputDisposal {
                session: StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
                binding: Box::new(binding.clone()),
                direction: SessionStreamRole::Input,
                side: StreamEndpointSide::Consumer,
            }
        );
        let encoded = desert_rust::serialize(&boundary, Vec::new()).unwrap();
        assert_eq!(
            desert_rust::deserialize::<SerializableToolAdmissionRefusal>(&encoded).unwrap(),
            boundary
        );
        let typed = boundary.clone().into_typed_schema_value().unwrap();
        assert_eq!(
            SerializableToolAdmissionRefusal::from_value(typed.value()).unwrap(),
            boundary
        );
        assert_eq!(
            cancellation.is_recorded().await.unwrap(),
            terminal != "open"
        );
        assert_eq!(oplog.current_oplog_index().await, before);
        assert_eq!(
            producer.stream_head(&handle).await.unwrap().closed,
            terminal != "open"
        );
        if terminal != "open" {
            assert!(
                cancellation
                    .replay_disposal_is_complete(None, &boundary, Some(OplogIndex::from_u64(30)))
                    .await
                    .unwrap()
            );
            let operation = crate::durable_host::tool::operation::tests::replay_operation(2);
            operation
                .install_recorded_admission_refusal(boundary.clone(), OplogIndex::from_u64(29));
            let waiting = cancellation.replay_disposal_is_complete(
                Some(&operation),
                &boundary,
                Some(OplogIndex::from_u64(30)),
            );
            tokio::pin!(waiting);
            assert!(futures::poll!(&mut waiting).is_pending());
            assert_eq!(operation.observed_admission_refusal(), None);
            operation
                .reproduce_admission_refusal(boundary.clone())
                .await;
            let error = waiting.await.unwrap_err();
            assert!(crate::durable_host::is_tool_attachment_live_admission_rejection(&error));
            assert_eq!(
                operation.observed_admission_refusal(),
                Some(boundary.clone())
            );
        } else {
            assert!(
                cancellation
                    .replay_disposal_is_complete(None, &boundary, Some(OplogIndex::from_u64(30)))
                    .await
                    .is_err()
            );
            assert!(
                !cancellation
                    .replay_disposal_is_complete(None, &boundary, None)
                    .await
                    .unwrap()
            );
            for mismatch in ["source", "session", "direction", "side"] {
                let operation = crate::durable_host::tool::operation::tests::replay_operation(2);
                let mut expected = boundary.clone();
                let SerializableToolAdmissionRefusal::BeforeDurableInputDisposal {
                    session,
                    binding,
                    direction,
                    side,
                } = &mut expected
                else {
                    unreachable!()
                };
                match mismatch {
                    "source" => {
                        binding.source =
                            StreamRecordReference::Local(LocalStreamId(OplogIndex::from_u64(99)))
                    }
                    "session" => {
                        *session =
                            StreamRegistrationInvocation::Local(uuid::Uuid::from_u128(404).into())
                    }
                    "direction" => *direction = SessionStreamRole::Output,
                    "side" => *side = StreamEndpointSide::Producer,
                    _ => unreachable!(),
                }
                operation
                    .install_recorded_admission_refusal(expected.clone(), OplogIndex::from_u64(29));
                let waiting =
                    cancellation.replay_disposal_is_complete(Some(&operation), &boundary, None);
                tokio::pin!(waiting);
                assert!(futures::poll!(&mut waiting).is_pending());
                assert_eq!(operation.observed_admission_refusal(), None);
                let exact = operation.reject_missing_replay_admission(&expected);
                tokio::pin!(exact);
                assert!(futures::poll!(&mut exact).is_pending());
                assert_eq!(operation.observed_admission_refusal(), None);
                operation
                    .reproduce_admission_refusal(expected.clone())
                    .await;
                let error = exact.await.unwrap_err();
                assert!(crate::durable_host::is_tool_attachment_live_admission_rejection(&error));
                assert!(
                    crate::durable_host::is_tool_attachment_live_admission_rejection(
                        &waiting.await.unwrap_err()
                    )
                );
            }

            let operation = crate::durable_host::tool::operation::tests::replay_operation(2);
            let (stdout, _consumer, _) = crate::durable_host::tool::attachment::attachment_pair(
                8,
                crate::durable_host::tool::attachment::AttachmentMemory::with_test_reservation(
                    false,
                    |_| async { None },
                ),
            );
            stdout.write(vec![1, 2, 3]).await.unwrap();
            assert!(operation.attach(None, Some(stdout.controller()), None));
            assert_eq!(
                operation
                    .activate_live_attachment_memory_accounting_at(Some(boundary.clone()))
                    .await,
                crate::durable_host::tool::operation::ToolLiveAdmissionOutcome::ResourceExhausted,
            );
            assert_eq!(
                operation.observed_admission_refusal(),
                Some(boundary.clone())
            );

            // The same check runs again after the natural-tail wait: a terminal selected
            // while that wait was pending prevents an unnecessary live admission.
            producer
                .end_open(
                    None,
                    handle.stream_id,
                    StreamTerminalAuthor::Guest,
                    StreamTerminalOrigin::Source,
                    StreamTerminal::Finished,
                )
                .await
                .unwrap();
            assert!(
                cancellation
                    .replay_disposal_is_complete(None, &boundary, None)
                    .await
                    .unwrap()
            );
        }
    }

    // A foreign producer need not be reachable when its exact consumer terminal is
    // journaled. A terminal for another source must not suppress cleanup of this one.
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let mut source = identity.invocation.clone();
    source.callee = crate::test_agent_id("offline-disposal-source");
    source.callee_fingerprint = AgentFingerprint(Uuid::from_u128(701));
    let session = StreamRegistrationInvocation::Local(identity.invocation.idempotency_key);
    let mut bindings = Vec::new();
    let mut readers = Vec::new();
    for transport_stream_id in [7, 8] {
        let mapping = StreamSessionMappingRecord {
            transport_stream_id,
            handle: DurableStreamHandle {
                format_version: 1,
                stream_id: StreamId(Uuid::from_u128(700 + u128::from(transport_stream_id))),
                producer_environment_id: source.callee_environment_id,
                producer: source.callee,
                expected_producer_fingerprint: source.callee_fingerprint,
                producer_generation: OplogIndex::NONE,
                source_invocation: source.clone(),
                component_revision: ComponentRevision::INITIAL,
                element_schema_fingerprint: SchemaFingerprintV1([0; 32]),
            },
            role: SessionStreamRole::Input,
        };
        let binding = StreamBindingRecord::foreign(&mapping);
        producer
            .append_session_record(
                None,
                StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: session.clone(),
                    mapping: binding.clone(),
                }),
            )
            .await
            .unwrap();
        readers.push(LocalStreamReaderId {
            introducing_oplog_index: oplog.current_oplog_index().await,
            binding_slot: 0,
        });
        bindings.push(binding);
    }
    producer
        .append_session_record(
            None,
            StreamSessionRecord::ConsumerItemValue(StreamConsumerItemValueRecord {
                format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                observation: StreamConsumerObservation::Guest {
                    parent_start_index: None,
                    invocation: None,
                },
                reobserves: None,
                session_key: session.clone(),
                reader_id: readers[0],
                source_offset: StreamOffset::new(OplogIndex::from_u64(36), 0),
                consumer_read_ordinal: 0,
                value: vec![1, 2],
                packed_u8: true,
                recursive_mappings: vec![],
            }),
        )
        .await
        .unwrap();
    let item_index = oplog.current_oplog_index().await;
    producer
        .append_session_record(
            None,
            StreamSessionRecord::ConsumerTerminal(StreamConsumerTerminalRecord {
                format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                observation: StreamConsumerObservation::Guest {
                    parent_start_index: None,
                    invocation: None,
                },
                reobserves: None,
                session_key: session.clone(),
                reader_id: readers[0],
                source_offset: StreamOffset::new(OplogIndex::from_u64(37), 0),
                consumer_read_ordinal: 2,
                authored_by: StreamTerminalAuthor::Guest,
                terminal: StreamTerminal::Finished,
            }),
        )
        .await
        .unwrap();
    let streams = StreamSession::open(producer, oplog.clone(), session, bindings.clone())
        .await
        .unwrap()
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
    let metadata = streams.current_control_metadata().await.unwrap();
    assert!(metadata.cancellation_intent(&bindings[0].source).is_none());
    assert!(metadata.has_consumer_terminal(&bindings[0]).unwrap());
    assert!(!metadata.has_consumer_terminal(&bindings[1]).unwrap());
    drop(metadata);
    let before = oplog.current_oplog_index().await;
    let replay_at = |horizon, skipped| {
        ReplayState::new_for_owner(
            None,
            OwnedAgentId {
                environment_id: identity.environment_id,
                agent_id: identity.agent_id,
            },
            oplog.clone(),
            skipped,
            None,
            crate::durable_host::tool::operation::OwnerToolOperations::new(),
            horizon,
            None,
            false,
            crate::durable_host::replay_state::ReplayOverlap::SERIAL,
        )
    };
    let replay = replay_at(before, Default::default()).await.unwrap();
    let prefix = replay_at(item_index, Default::default()).await.unwrap();
    let deleted = replay_at(
        before,
        golem_common::model::regions::DeletedRegions::from_regions([
            golem_common::model::regions::OplogRegion::from_range(
                item_index.as_u64()..=before.as_u64(),
            ),
        ]),
    )
    .await
    .unwrap();
    let mut cancellation = DroppedDurableInput {
        streams: streams.clone(),
        transport_stream_id: 7,
        consumer_read_ordinal: 3,
        direction: SessionStreamRole::Input,
        side: StreamEndpointSide::Consumer,
    };
    assert_eq!(
        cancellation
            .unreproduced_guest_observation(&replay)
            .await
            .unwrap(),
        None
    );
    cancellation.consumer_read_ordinal = 0;
    assert_eq!(
        cancellation
            .unreproduced_guest_observation(&deleted)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        cancellation
            .unreproduced_guest_observation(&replay)
            .await
            .unwrap(),
        Some(item_index)
    );
    cancellation.consumer_read_ordinal = 1;
    assert_eq!(
        cancellation
            .unreproduced_guest_observation(&replay)
            .await
            .unwrap(),
        Some(item_index)
    );
    cancellation.consumer_read_ordinal = 2;
    assert_eq!(
        cancellation
            .unreproduced_guest_observation(&replay)
            .await
            .unwrap(),
        Some(before)
    );
    assert_eq!(
        cancellation
            .unreproduced_guest_observation(&prefix)
            .await
            .unwrap(),
        None
    );
    cancellation.consumer_read_ordinal = 3;
    let boundary = cancellation.disposal_boundary().unwrap();
    assert!(
        cancellation
            .replay_disposal_is_complete(None, &boundary, Some(OplogIndex::from_u64(30)))
            .await
            .unwrap()
    );
    let unrelated = DroppedDurableInput {
        streams: streams.clone(),
        transport_stream_id: 8,
        consumer_read_ordinal: 0,
        direction: SessionStreamRole::Input,
        side: StreamEndpointSide::Consumer,
    };
    assert_eq!(
        unrelated
            .unreproduced_guest_observation(&replay)
            .await
            .unwrap(),
        None
    );
    assert!(
        unrelated
            .replay_disposal_is_complete(
                None,
                &unrelated.disposal_boundary().unwrap(),
                Some(OplogIndex::from_u64(30)),
            )
            .await
            .is_err()
    );
    assert_eq!(oplog.current_oplog_index().await, before);
    assert_eq!(
        streams
            .current_control_metadata()
            .await
            .unwrap()
            .consumer_record_count(readers[0]),
        2
    );
    for delivered in [false, true] {
        let endpoint = streams
            .endpoint(
                streams.mapping(7).unwrap().handle,
                0,
                SessionStreamRole::Input,
            )
            .await
            .unwrap();
        let (sink, mut drops) = mpsc::unbounded_channel();
        let mut input =
            DurableInputProducer::new(endpoint).with_drop_cleanup(sink, Arc::new(|| false));
        input.input.consumer_read_ordinal = 3;
        let observer = input.track_guest_consumption(Box::new(|_| Ok(())));
        assert_eq!(input.guest_read_ordinal.load(Ordering::Acquire), 0);
        observer(if delivered {
            TerminalConsumption::Delivered
        } else {
            TerminalConsumption::NotDelivered
        })
        .unwrap();
        drop(input);
        let DropEvent::CancelDroppedDurableInput { cancellation } = drops.recv().await.unwrap()
        else {
            panic!("expected disposal")
        };
        assert_eq!(
            cancellation.consumer_read_ordinal,
            if delivered { 3 } else { 0 }
        );
        assert_eq!(
            cancellation
                .unreproduced_guest_observation(&replay)
                .await
                .unwrap(),
            if delivered { None } else { Some(item_index) }
        );
    }
}

/// How `check_dropped_input_cancellation` drops the durable input endpoint.
enum DroppedInput {
    /// A producer that was never finished.
    Producer,
    /// An unread stream resource, after a copy was moved out for transfer.
    UnreadResource,
    /// A stream handle in the resource table that the host rejects.
    RejectedHandle,
}

async fn check_dropped_input_cancellation(dropped: DroppedInput) {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let attempt_id = AttemptId::fresh();
    let attachment_id = AttachmentId::primary(
        identity.environment_id,
        &identity.agent_id,
        &identity.invocation.idempotency_key,
    )
    .unwrap();
    let pending_invocation_oplog_index = append_prepared_pending(
        producer.as_ref(),
        oplog.as_ref(),
        &identity,
        attachment_id,
        attempt_id,
        &handle,
        SessionStreamRole::Output,
    )
    .await;
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Attached(StreamSessionAttachedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: identity.invocation.idempotency_key,
                acceptance: oplog.session_acceptance(&identity.invocation.idempotency_key),
                attachment_id,
                attempt_id,
                epoch: 1,
                pending_invocation_oplog_index,
            }),
        )
        .await
        .unwrap();
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 7,
        handle: handle.clone(),
        role: SessionStreamRole::Output,
    };
    let binding = persist_local_mapping(
        &producer,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        &mapping,
    )
    .await;
    let streams = StreamSession::open(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [binding],
    )
    .await
    .unwrap()
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())))
    .with_attachment(1, attempt_id);
    let source_cancelled = tokio_util::sync::CancellationToken::new();
    producer.register_source_cancellation(handle.stream_id, source_cancelled.clone());
    let (drop_event_sink, mut drop_events) = mpsc::unbounded_channel();
    let endpoint = streams
        .endpoint(handle.clone(), 0, SessionStreamRole::Output)
        .await
        .unwrap();
    match dropped {
        DroppedInput::UnreadResource => {
            let stream = SchemaValueStream::from_host_endpoint(endpoint);
            let moved = stream.take_for_transfer().unwrap();
            DurableInputProducer::drop_unread(stream, drop_event_sink.clone(), Arc::new(|| false));
            assert!(drop_events.try_recv().is_err());
            assert!(!source_cancelled.is_cancelled());
            DurableInputProducer::drop_unread(moved, drop_event_sink, Arc::new(|| false));
        }
        DroppedInput::Producer => drop(
            DurableInputProducer::new(endpoint)
                .with_drop_cleanup(drop_event_sink, Arc::new(|| false)),
        ),
        DroppedInput::RejectedHandle => {
            let mut table = wasmtime::component::ResourceTable::new();
            let handle = table
                .push(golem_schema::schema::SchemaValueStreamHandleRep::new(
                    SchemaValueStream::from_host_endpoint(endpoint),
                ))
                .unwrap();
            crate::durable_host::schema_value_stream::dispose_stream_handle(
                &mut table,
                handle,
                drop_event_sink,
                Arc::new(|| false),
            )
            .unwrap();
        }
    }
    let cancellation = match drop_events.recv().await.unwrap() {
        DropEvent::CancelDroppedDurableInput { cancellation } => cancellation,
        event => panic!("unexpected drop event: {event:?}"),
    };
    cancellation.cancel().await.unwrap();
    assert!(source_cancelled.is_cancelled());

    let current = oplog.current_oplog_index().await;
    let mut intents = 0;
    let mut cancellations = 0;
    for (_, entry) in oplog
        .read_exact(TEST_READ, OplogIndex::INITIAL, current.as_u64())
        .await
        .unwrap()
    {
        match entry {
            OplogEntry::StreamSession { record, .. } => {
                if let StreamSessionRecord::ConsumerCancelIntent(intent) =
                    streams.download_record(record).await.unwrap()
                    && intent.source
                        == producer
                            .local_binding(0, &handle, SessionStreamRole::Output)
                            .await
                            .unwrap()
                            .source
                {
                    intents += 1;
                    assert_eq!(intent.cancellation.direction, SessionStreamRole::Output);
                    assert_eq!(intent.cancellation.side, StreamEndpointSide::Consumer);
                    assert_eq!(intent.cancellation.authored_by, StreamTerminalAuthor::Guest);
                    assert_eq!(
                        intent.cancellation.terminal,
                        StreamTerminal::ConsumerCancelled {
                            details: Some("guest dropped its durable readable stream end".into())
                        }
                    );
                }
            }
            OplogEntry::StreamTerminal { record, .. } => {
                let cancellation = oplog.download_payload(record).await.unwrap();
                if cancellation.stream_id.0 != OplogIndex::NONE {
                    cancellations += 1;
                    assert_eq!(cancellation.authored_by, StreamTerminalAuthor::Guest);
                    assert_eq!(
                        cancellation.terminal,
                        StreamTerminal::ConsumerCancelled {
                            details: Some("guest dropped its durable readable stream end".into())
                        }
                    );
                }
            }
            _ => {}
        }
    }
    assert_eq!(intents, 1);
    assert_eq!(cancellations, 1);
}

#[test]
async fn dropped_input_cancellation_is_skipped_once_the_attachment_is_fenced() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let attempt_id = AttemptId::fresh();
    let attachment_id = AttachmentId::primary(
        identity.environment_id,
        &identity.agent_id,
        &identity.invocation.idempotency_key,
    )
    .unwrap();
    let pending_invocation_oplog_index = append_prepared_pending(
        producer.as_ref(),
        oplog.as_ref(),
        &identity,
        attachment_id,
        attempt_id,
        &handle,
        SessionStreamRole::Output,
    )
    .await;
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Attached(StreamSessionAttachedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: identity.invocation.idempotency_key,
                acceptance: oplog.session_acceptance(&identity.invocation.idempotency_key),
                attachment_id,
                attempt_id,
                epoch: 1,
                pending_invocation_oplog_index,
            }),
        )
        .await
        .unwrap();
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 7,
        handle: handle.clone(),
        role: SessionStreamRole::Output,
    };
    persist_mapping(
        &producer,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        &mapping,
    )
    .await;
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [mapping],
    )
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())))
    .with_attachment(1, attempt_id);
    let source_cancelled = tokio_util::sync::CancellationToken::new();
    producer.register_source_cancellation(handle.stream_id, source_cancelled.clone());
    let (drop_event_sink, mut drop_events) = mpsc::unbounded_channel();
    let input = DurableInputProducer::new(
        streams
            .endpoint(handle.clone(), 0, SessionStreamRole::Output)
            .await
            .unwrap(),
    )
    .with_drop_cleanup(drop_event_sink, Arc::new(|| false));

    drop(input);
    let cancellation = match drop_events.recv().await.unwrap() {
        DropEvent::CancelDroppedDurableInput { cancellation } => cancellation,
        event => panic!("unexpected drop event: {event:?}"),
    };
    assert!(streams.detach_current().await.unwrap());
    assert!(streams.ensure_current_attachment().await.is_err());
    let before_cancellation = oplog.current_oplog_index().await;

    cancellation.cancel().await.unwrap();

    assert!(!source_cancelled.is_cancelled());
    assert_eq!(oplog.current_oplog_index().await, before_cancellation);
}

#[test]
async fn guest_authored_input_cancellation_targets_the_current_attachment_epoch() {
    let identity = identity();
    let attachment_id = AttachmentId::primary(
        identity.environment_id,
        &identity.agent_id,
        &identity.invocation.idempotency_key,
    )
    .unwrap();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let start_attempt_id = AttemptId::fresh();
    let pending_invocation_oplog_index = append_prepared_pending(
        producer.as_ref(),
        oplog.as_ref(),
        &identity,
        attachment_id,
        start_attempt_id,
        &handle,
        SessionStreamRole::Input,
    )
    .await;
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Attached(StreamSessionAttachedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: identity.invocation.idempotency_key,
                acceptance: oplog.session_acceptance(&identity.invocation.idempotency_key),
                attachment_id,
                attempt_id: start_attempt_id,
                epoch: 1,
                pending_invocation_oplog_index,
            }),
        )
        .await
        .unwrap();
    let transport = open_local_session(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [StreamSessionMappingRecord {
            transport_stream_id: 7,
            handle: handle.clone(),
            role: SessionStreamRole::Input,
        }],
    )
    .await
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())))
    .with_attachment(1, start_attempt_id);
    let guest = open_local_session(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [StreamSessionMappingRecord {
            transport_stream_id: 7,
            handle: handle.clone(),
            role: SessionStreamRole::Input,
        }],
    )
    .await
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
    let source_cancelled = tokio_util::sync::CancellationToken::new();
    producer.register_source_cancellation(handle.stream_id, source_cancelled.clone());

    assert!(transport.detach_current().await.unwrap());
    let resume_attempt_id = AttemptId::fresh();
    transport
        .commit_resume_attempt(StreamSessionResumeAttemptRecord {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            session_key: identity.invocation.idempotency_key,
            attempt: ResumeAttemptDescriptor {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                operation: StreamResumeOperation::Resume,
                session_key: identity.invocation.clone(),
                attachment_id,
                expected_callee_fingerprint: identity.fingerprint,
                attempt_id: resume_attempt_id,
                expected_epoch: 1,
                effective_identity: vec![3],
                cursors: Vec::new(),
                live_join_buffer_events: 8,
            },
            accepted_epoch: 2,
        })
        .await
        .unwrap();
    assert!(transport.ensure_current_attachment().await.is_err());
    assert!(guest.ensure_current_attachment().await.is_err());

    guest
        .cancel_stream(
            7,
            consumer_cancellation(
                SessionStreamRole::Input,
                Some("guest dropped input readable end".to_string()),
            ),
            None,
        )
        .await
        .unwrap();

    assert!(source_cancelled.is_cancelled());
    let current = oplog.current_oplog_index().await;
    let mut intents = Vec::new();
    for (_, entry) in oplog
        .read_exact(TEST_READ, OplogIndex::INITIAL, current.as_u64())
        .await
        .unwrap()
    {
        if let OplogEntry::StreamSession { record, .. } = entry
            && let StreamSessionRecord::ConsumerCancelIntent(record) =
                guest.download_record(record).await.unwrap()
        {
            intents.push(record);
        }
    }
    assert_eq!(intents.len(), 1);
    assert_eq!(
        intents[0].source,
        producer
            .local_binding(0, &handle, SessionStreamRole::Input)
            .await
            .unwrap()
            .source
    );
    assert_eq!(intents[0].epoch, 2);
    assert_eq!(
        intents[0].cancellation,
        consumer_cancellation(
            SessionStreamRole::Input,
            Some("guest dropped input readable end".to_string())
        )
    );

    for _ in 0..2050 {
        oplog
            .add(OplogEntry::interrupted())
            .await
            .expect("oplog write");
    }
    drop(guest.current_control_metadata().await.unwrap());
    oplog.take_read_ranges();
    let after_cancellation = oplog.current_oplog_index().await;
    guest
        .cancel_stream(
            7,
            consumer_cancellation(
                SessionStreamRole::Input,
                Some("guest dropped input readable end".to_string()),
            ),
            None,
        )
        .await
        .unwrap();
    assert_eq!(oplog.current_oplog_index().await, after_cancellation);
    assert!(
        oplog.take_read_ranges().is_empty(),
        "repeated cancellation must reuse the indexed intent"
    );
}

#[test]
async fn dropping_input_producer_during_runtime_teardown_does_not_schedule_cancellation() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 7,
        handle: handle.clone(),
        role: SessionStreamRole::Output,
    };
    persist_mapping(
        &producer,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        &mapping,
    )
    .await;
    let streams = StreamSession::new(
        producer,
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [mapping],
    );
    let (drop_event_sink, mut drop_events) = mpsc::unbounded_channel();
    let input = DurableInputProducer::new(
        streams
            .endpoint(handle, 0, SessionStreamRole::Output)
            .await
            .unwrap(),
    )
    .with_drop_cleanup(drop_event_sink, Arc::new(|| true));

    drop(input);
    assert!(drop_events.try_recv().is_err());
}

#[test]
#[test_r::timeout("30s")]
async fn reverted_caller_reestablishes_foreign_reader_without_repeating_invocation() {
    use crate::services::oplog::DurableStreamOplogRecord;
    use golem_common::model::durable_stream::StreamAttachmentFinalizationReason;

    for remote_state in ["missing", "prepared", "active", "finalized"] {
        let source = identity();
        let producer = DurableStreamStore::load(
            Arc::new(TestOplog::default()),
            source.environment_id,
            source.agent_id,
            source.fingerprint,
            None,
        )
        .await
        .unwrap();
        let handle = producer
            .register(
                None,
                registration(
                    &source,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: source.invocation.clone(),
                        root_kind: StreamRootKind::MethodResult,
                        recursive_value_path: vec![],
                    },
                    StreamSourceKind::InvocationOutput,
                ),
            )
            .await
            .unwrap()
            .value;
        let offsets = producer
            .write_items(
                None,
                handle.stream_id,
                0,
                StreamItemsPayload::PackedU8(vec![13, 29]),
            )
            .await
            .unwrap()
            .value;
        let terminal = producer
            .end(
                None,
                handle.stream_id,
                2,
                StreamTerminalAuthor::Guest,
                StreamTerminal::Finished,
            )
            .await
            .unwrap()
            .value;
        let mut consumer = identity();
        consumer.agent_id = crate::test_agent_id("reverted-caller");
        consumer.fingerprint = AgentFingerprint::new();
        consumer.invocation.callee = consumer.agent_id;
        consumer.invocation.callee_fingerprint = consumer.fingerprint;
        let owner = OwnedAgentId::new(consumer.environment_id, &consumer.agent_id);
        let oplog = Arc::new(TestOplog::default());
        oplog.add(OplogEntry::recovery_succeeded()).await.unwrap();
        let local = DurableStreamStore::load(
            oplog.clone(),
            consumer.environment_id,
            consumer.agent_id,
            consumer.fingerprint,
            None,
        )
        .await
        .unwrap();
        let streams = StreamSession::new(
            local.clone(),
            oplog.clone(),
            StreamRegistrationInvocation::Remote(source.invocation.clone()),
            [],
        )
        .with_consumer_invocation(consumer.invocation.clone())
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())))
        .with_attachment(7, AttemptId::fresh());
        let old = streams.attachment_key(&handle, 7).unwrap();
        let mapping = StreamSessionMappingRecord {
            transport_stream_id: 17,
            handle: handle.clone(),
            role: SessionStreamRole::Output,
        };
        for record in [
            StreamSessionRecord::TopologyPrepared(StreamTopologyPreparedRecord {
                format_version: 1,
                session_key: source.invocation.clone(),
                attachment: old.clone(),
                mapping: mapping.clone(),
            }),
            StreamSessionRecord::TopologyActivated(StreamTopologyActivatedRecord {
                format_version: 1,
                session_key: source.invocation.clone(),
                attachment: old.clone(),
                mapping: mapping.clone(),
            }),
        ] {
            streams.append_record(None, record).await.unwrap();
        }
        let reader_id = persist_mapping(
            &local,
            StreamRegistrationInvocation::Remote(source.invocation.clone()),
            &mapping,
        )
        .await;
        streams
            .append_record(
                None,
                StreamSessionRecord::ConsumerItemValue(StreamConsumerItemValueRecord {
                    format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                    observation: StreamConsumerObservation::Host,
                    reobserves: None,
                    session_key: StreamRegistrationInvocation::Remote(source.invocation.clone()),
                    reader_id,
                    source_offset: offsets[0],
                    consumer_read_ordinal: 0,
                    value: vec![13],
                    packed_u8: true,
                    recursive_mappings: vec![],
                }),
            )
            .await
            .unwrap();
        let cut_index = oplog.current_oplog_index().await;
        streams
            .append_record(
                None,
                StreamSessionRecord::ConsumerTerminal(StreamConsumerTerminalRecord {
                    format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                    observation: StreamConsumerObservation::Host,
                    reobserves: None,
                    session_key: StreamRegistrationInvocation::Remote(source.invocation.clone()),
                    reader_id,
                    source_offset: terminal,
                    consumer_read_ordinal: 1,
                    authored_by: StreamTerminalAuthor::Guest,
                    terminal: StreamTerminal::Finished,
                }),
            )
            .await
            .unwrap();
        if remote_state != "missing" {
            producer.prepare_attachment(old.clone(), 100).await.unwrap();
            if remote_state != "prepared" {
                producer
                    .activate_attachment(old.clone(), 101)
                    .await
                    .unwrap();
            }
            if remote_state == "finalized" {
                producer
                    .finalize_attachment(
                        old.clone(),
                        StreamAttachmentFinalizationReason::ConsumerFinalized,
                        102,
                    )
                    .await
                    .unwrap();
            }
        }
        let cut = DurableStreamStore::prepare_fork_cut(
            oplog.as_ref(),
            (&owner, consumer.fingerprint),
            (&owner, consumer.fingerprint),
            oplog.current_oplog_index().await,
            cut_index,
            None,
            [0; 32],
            true,
        )
        .await
        .unwrap();
        assert_eq!(cut.epoch_floor, 8);
        let region = cut.revert.clone().unwrap();
        let marker =
            DurableStreamOplogRecord::Session(None, Box::new(StreamSessionRecord::ForkCut(cut)))
                .into_inline_entry();
        oplog
            .add_pair(
                OplogEntry::revert(
                    region,
                    ComponentRevision::INITIAL,
                    Box::new(golem_common::model::caller::Caller::anonymous()),
                ),
                Box::new(move |_| marker),
            )
            .await
            .unwrap();
        drop(streams);
        drop(local);
        let local = DurableStreamStore::load(
            oplog.clone(),
            consumer.environment_id,
            consumer.agent_id,
            consumer.fingerprint,
            None,
        )
        .await
        .unwrap();
        let rpc = Arc::new(AttachedProducerRpc {
            producer: producer.clone(),
            cancellation_owner: None,
            stall_next_cancel: Default::default(),
            scripted_reads: Mutex::default(),
            pending_read: Mutex::default(),
            read_requests: Mutex::default(),
        });
        let streams = StreamSession::new(
            local,
            oplog.clone(),
            StreamRegistrationInvocation::Remote(source.invocation.clone()),
            [],
        )
        .with_consumer_invocation(consumer.invocation.clone())
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog)))
        .with_rpc(rpc.clone())
        .with_auth_ctx(Arc::new(AuthCtx::System));
        streams.recover_session_mappings().await.unwrap();
        assert_eq!(streams.attachment_epoch, 8);
        let reader_id = streams
            .current_control_metadata()
            .await
            .unwrap()
            .reader_id(&StreamBindingRecord::foreign(&mapping))
            .unwrap();
        let history = streams.consumer_history(reader_id).await.unwrap();
        assert_eq!(history.events.len(), 1);
        assert_eq!(
            history.events.back().map(|event| event.offset),
            Some(offsets[0])
        );
        assert_eq!(history.after, Some(offsets[0]));
        assert!(!history.terminal);
        // Reader construction must establish the projected attachment without relying on
        // the background recovery loop running first.
        let mut reader = streams
            .stream_reader(mapping.clone(), history.after)
            .await
            .unwrap();
        let event = reader.next().await.unwrap().unwrap();
        assert_eq!(event.offset, offsets[1]);
        assert_eq!(
            event.payload,
            CommittedProducerStreamEventPayload::PackedU8(29)
        );
        let requests = rpc.read_requests.lock().await;
        assert_eq!(requests[0].attachment.epoch, 8);
        assert_eq!(requests[0].attachment.session_key, source.invocation);
        assert_eq!(requests[0].after, history.after);
        assert_eq!(producer.inspect_attachments().await.len(), 1);
        assert!(matches!(
            producer
                .read_attached_segment(&old, &handle, 113, None, None)
                .await,
            Err(StreamStoreError::StaleEpoch { current: 8, .. })
        ));
    }
}

#[test]
#[test_r::timeout("30s")]
async fn detached_continuation_activates_prepared_and_new_foreign_inputs() {
    use crate::services::oplog::DurableStreamOplogRecord;

    for revert in [true, false] {
        let consumer = identity();
        let mut source = identity();
        source.agent_id = crate::test_agent_id("input-producer");
        source.fingerprint = AgentFingerprint::new();
        source.invocation.callee = source.agent_id;
        source.invocation.callee_fingerprint = source.fingerprint;
        let remote = DurableStreamStore::load(
            Arc::new(TestOplog::default()),
            source.environment_id,
            source.agent_id,
            source.fingerprint,
            None,
        )
        .await
        .unwrap();
        let mut handles = vec![];
        for field in 0..2 {
            handles.push(
                remote
                    .register(
                        None,
                        registration(
                            &source,
                            StreamRegistrationCoordinate::Root {
                                invocation_id: source.invocation.clone(),
                                root_kind: StreamRootKind::MethodInput,
                                recursive_value_path: vec![StreamValuePathStep::RecordField(field)],
                            },
                            StreamSourceKind::AgentHostedInput,
                        ),
                    )
                    .await
                    .unwrap()
                    .value,
            );
        }
        let handle = &handles[0];
        remote
            .write_items(
                None,
                handle.stream_id,
                0,
                StreamItemsPayload::PackedU8(vec![17]),
            )
            .await
            .unwrap();
        let rpc = Arc::new(AttachedProducerRpc {
            producer: remote.clone(),
            cancellation_owner: None,
            stall_next_cancel: Default::default(),
            scripted_reads: Mutex::default(),
            pending_read: Mutex::default(),
            read_requests: Mutex::default(),
        });
        let oplog = Arc::new(TestOplog::default());
        oplog.add(OplogEntry::recovery_succeeded()).await.unwrap();
        let local = DurableStreamStore::load(
            oplog.clone(),
            consumer.environment_id,
            consumer.agent_id,
            consumer.fingerprint,
            None,
        )
        .await
        .unwrap();
        let attachment_id = AttachmentId::primary(
            consumer.environment_id,
            &consumer.agent_id,
            &consumer.invocation.idempotency_key,
        )
        .unwrap();
        let attempt_id = AttemptId::fresh();
        let pending = append_prepared_pending(
            &local,
            &oplog,
            &consumer,
            attachment_id,
            attempt_id,
            handle,
            SessionStreamRole::Input,
        )
        .await;
        local
            .append_session_record(
                None,
                StreamSessionRecord::Attached(StreamSessionAttachedRecord {
                    format_version: 1,
                    session_key: consumer.invocation.idempotency_key,
                    acceptance: oplog.session_acceptance(&consumer.invocation.idempotency_key),
                    attachment_id,
                    attempt_id,
                    epoch: 1,
                    pending_invocation_oplog_index: pending,
                }),
            )
            .await
            .unwrap();
        let streams = StreamSession::new(
            local.clone(),
            oplog.clone(),
            StreamRegistrationInvocation::Local(consumer.invocation.idempotency_key),
            [],
        )
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())))
        .with_rpc(rpc.clone())
        .with_auth_ctx(Arc::new(AuthCtx::System))
        .with_attachment(1, attempt_id);
        streams
            .prepare_foreign_mapping(
                StreamSessionMappingRecord {
                    transport_stream_id: 7,
                    handle: handle.clone(),
                    role: SessionStreamRole::Input,
                },
                1,
            )
            .await
            .unwrap();
        let cut_index = oplog.current_oplog_index().await;
        let source_owner = OwnedAgentId::new(consumer.environment_id, &consumer.agent_id);
        let mut target = consumer.invocation.clone();
        if !revert {
            target.callee = crate::test_agent_id("forked-callee");
            target.callee_fingerprint = AgentFingerprint::new();
        } else {
            oplog.add(OplogEntry::recovery_succeeded()).await.unwrap();
        }
        let owner = OwnedAgentId::new(target.callee_environment_id, &target.callee);
        let cut = DurableStreamStore::prepare_fork_cut(
            oplog.as_ref(),
            (&source_owner, consumer.fingerprint),
            (&owner, target.callee_fingerprint),
            oplog.current_oplog_index().await,
            cut_index,
            None,
            [0; 32],
            revert,
        )
        .await
        .unwrap();
        let epoch = if revert { 2 } else { 1 };
        assert_eq!(cut.epoch_floor, epoch);
        let region = cut.revert.clone();
        let marker =
            DurableStreamOplogRecord::Session(None, Box::new(StreamSessionRecord::ForkCut(cut)))
                .into_inline_entry();
        if let Some(region) = region {
            oplog
                .add_pair(
                    OplogEntry::revert(
                        region,
                        ComponentRevision::INITIAL,
                        Box::new(golem_common::model::caller::Caller::anonymous()),
                    ),
                    Box::new(move |_| marker),
                )
                .await
                .unwrap();
        } else {
            oplog.add(marker).await.unwrap();
        }
        drop(streams);
        drop(local);
        let local = DurableStreamStore::load(
            oplog.clone(),
            target.callee_environment_id,
            target.callee,
            target.callee_fingerprint,
            None,
        )
        .await
        .unwrap();
        let streams = StreamSession::new(
            local,
            oplog.clone(),
            StreamRegistrationInvocation::Local(target.idempotency_key),
            [],
        )
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())))
        .with_rpc(rpc.clone())
        .with_auth_ctx(Arc::new(AuthCtx::System));
        let pinned = streams.clone().with_attachment(1, attempt_id);
        assert!(pinned.ensure_current_attachment().await.is_err());
        let topologies = streams
            .current_control_metadata()
            .await
            .unwrap()
            .recovery_topologies(&source_owner, &consumer.invocation)
            .unwrap();
        assert!(topologies.is_empty());
        streams.recover_session_mappings().await.unwrap();
        let mapping = streams.mapping(7).unwrap();
        let attachment = streams.attachment_key(&mapping.handle, epoch).unwrap();
        assert_eq!(attachment.epoch, epoch);
        streams
            .require_local_session_attachment(&attachment)
            .await
            .unwrap();
        streams
            .activate_forwarded_mapping(attachment.clone(), mapping.clone(), remote.clone(), 110)
            .await
            .unwrap();
        assert_eq!(
            streams
                .topology_state(&attachment, Some(&mapping))
                .await
                .unwrap(),
            ConsumerAttachmentStatus::Active
        );
        let mut reader = streams.stream_reader(mapping.clone(), None).await.unwrap();
        assert_eq!(
            reader.next().await.unwrap().unwrap().payload,
            CommittedProducerStreamEventPayload::PackedU8(17)
        );
        streams
            .ensure_nested_mapping(None, handles[1].clone(), SessionStreamRole::Input)
            .await
            .unwrap();
        assert!(
            !streams
                .authoritative_attachment_state()
                .await
                .unwrap()
                .attached
        );
        assert!(pinned.ensure_current_attachment().await.is_err());
        assert!(
            remote
                .inspect_attachments()
                .await
                .iter()
                .any(|view| view.key.stream_id == handles[1].stream_id
                    && view.key.epoch == epoch
                    && view.key.consumer == target.callee)
        );
        // A topology discovered while detached survives another loss of resident state.
        remote
            .write_items(
                None,
                handles[1].stream_id,
                0,
                StreamItemsPayload::PackedU8(vec![23]),
            )
            .await
            .unwrap();
        drop(reader);
        drop(streams);
        let recovered = DurableStreamStore::load(
            oplog.clone(),
            target.callee_environment_id,
            target.callee,
            target.callee_fingerprint,
            None,
        )
        .await
        .unwrap();
        let recovered = StreamSession::new(
            recovered,
            oplog.clone(),
            StreamRegistrationInvocation::Local(target.idempotency_key),
            [],
        )
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())))
        .with_rpc(rpc.clone())
        .with_auth_ctx(Arc::new(AuthCtx::System));
        recovered.recover_session_mappings().await.unwrap();
        let mut nested = recovered
            .stream_reader(
                recovered
                    .mapping_for_handle(&handles[1], SessionStreamRole::Input)
                    .unwrap(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            nested.next().await.unwrap().unwrap().payload,
            CommittedProducerStreamEventPayload::PackedU8(23)
        );
        assert!(pinned.ensure_current_attachment().await.is_err());
    }
}

#[test]
async fn closed_foreign_journal_replays_after_source_finalization_and_epoch_change() {
    let source = identity();
    let source_oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        source_oplog.clone(),
        source.environment_id,
        source.agent_id,
        source.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &source,
                StreamRegistrationCoordinate::Root {
                    invocation_id: source.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let mut consumer = identity();
    consumer.agent_id = crate::test_agent_id("closed-journal-consumer");
    consumer.fingerprint = AgentFingerprint::new();
    consumer.invocation.callee = consumer.agent_id;
    consumer.invocation.callee_fingerprint = consumer.fingerprint;
    let oplog = Arc::new(TestOplog::default());
    let local = DurableStreamStore::load(
        oplog.clone(),
        consumer.environment_id,
        consumer.agent_id,
        consumer.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        local,
        oplog.clone(),
        StreamRegistrationInvocation::Remote(source.invocation.clone()),
        [],
    )
    .with_consumer_invocation(consumer.invocation.clone())
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
    let attachment = streams.attachment_key(&handle, 1).unwrap();
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 1,
        handle: handle.clone(),
        role: SessionStreamRole::Output,
    };
    for record in [
        StreamSessionRecord::TopologyPrepared(StreamTopologyPreparedRecord {
            format_version: 1,
            session_key: source.invocation.clone(),
            attachment: attachment.clone(),
            mapping: mapping.clone(),
        }),
        StreamSessionRecord::TopologyActivated(StreamTopologyActivatedRecord {
            format_version: 1,
            session_key: source.invocation.clone(),
            attachment: attachment.clone(),
            mapping: mapping.clone(),
        }),
        StreamSessionRecord::Mapping(
            golem_common::model::durable_stream::StreamSessionMappingUpdateRecord {
                format_version: 1,
                session_key: StreamRegistrationInvocation::Remote(source.invocation.clone()),
                mapping: StreamBindingRecord::foreign(&mapping),
            },
        ),
    ] {
        assert!(record.has_supported_format());
        streams.append_record(None, record).await.unwrap();
    }
    producer
        .prepare_attachment(attachment.clone(), 100)
        .await
        .unwrap();
    producer
        .activate_attachment(attachment.clone(), 100)
        .await
        .unwrap();
    producer
        .end(
            None,
            handle.stream_id,
            0,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();
    let source_offset = producer
        .input_high_water(handle.stream_id)
        .await
        .unwrap()
        .unwrap()
        .resulting_offset;
    streams
        .append_record(
            None,
            StreamSessionRecord::ConsumerTerminal(StreamConsumerTerminalRecord {
                format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                observation: StreamConsumerObservation::Host,
                reobserves: None,
                session_key: StreamRegistrationInvocation::Remote(source.invocation.clone()),
                reader_id: streams
                    .current_control_metadata()
                    .await
                    .unwrap()
                    .reader_id(&StreamBindingRecord::foreign(&mapping))
                    .unwrap(),
                source_offset,
                consumer_read_ordinal: 0,
                authored_by: StreamTerminalAuthor::Guest,
                terminal: StreamTerminal::Finished,
            }),
        )
        .await
        .unwrap();
    streams.commit_consumer_journal().await.unwrap();
    producer.finalize_attachment(attachment.clone(), golem_common::model::durable_stream::StreamAttachmentFinalizationReason::ConsumerFinalized, 101).await.unwrap();
    let mut next_attachment = attachment;
    next_attachment.epoch = 2;
    assert!(
        producer
            .prepare_attachment(next_attachment, 102)
            .await
            .is_ok()
    );
    drop(streams);
    drop(producer);
    drop(source_oplog);

    // Reconstruct after the journal commit but before delivering the terminal to the guest.
    let local = DurableStreamStore::load(
        oplog.clone(),
        consumer.environment_id,
        consumer.agent_id,
        consumer.fingerprint,
        None,
    )
    .await
    .unwrap();
    let restarted = StreamSession::new(
        local,
        oplog.clone(),
        StreamRegistrationInvocation::Remote(source.invocation),
        [],
    )
    .with_consumer_invocation(consumer.invocation)
    .with_attachment(2, AttemptId(Uuid::new_v4()))
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog)));
    restarted.recover_session_mappings().await.unwrap();
    assert!(
        restarted
            .has_journaled_consumer_terminal(&mapping)
            .await
            .unwrap()
    );
    let mut wrong_mapping = mapping;
    wrong_mapping.handle.expected_producer_fingerprint = AgentFingerprint::new();
    assert!(
        restarted
            .has_journaled_consumer_terminal(&wrong_mapping)
            .await
            .is_err()
    );
    let endpoint = restarted
        .endpoint(handle, 0, SessionStreamRole::Output)
        .await
        .unwrap();
    assert!(
        endpoint.reader.is_none(),
        "closed replay must not open a remote source"
    );
    let mut replay = DurableInputProducer::new(endpoint);
    replay.begin_receive();
    let read = replay.pending.take().unwrap().await.unwrap();
    assert!(read.journaled);
    assert!(matches!(
        read.event.unwrap().payload,
        CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Finished)
    ));
}

#[test]
async fn mapped_source_unavailable_replays_as_permanent_without_cancelling_source() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 1,
        handle: handle.clone(),
        role: SessionStreamRole::Input,
    };
    let streams = open_local_session(
        producer,
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [mapping],
    )
    .await;
    streams
        .append_record(
            None,
            StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: StreamRegistrationInvocation::Local(
                    streams.session_key.idempotency_key,
                ),
                mapping: StreamBindingRecord {
                    transport_stream_id: 1,
                    source: streams
                        .producer
                        .local_binding(1, &handle, SessionStreamRole::Input)
                        .await
                        .unwrap()
                        .source,
                    role: SessionStreamRole::Input,
                },
            }),
        )
        .await
        .unwrap();
    let reader_id = LocalStreamReaderId {
        introducing_oplog_index: streams.oplog.current_oplog_index().await,
        binding_slot: 0,
    };
    streams
        .append_record(
            None,
            StreamSessionRecord::SourceUnavailable(
                golem_common::base_model::durable_stream::StreamSourceUnavailableRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: StreamRegistrationInvocation::Local(
                        streams.session_key.idempotency_key,
                    ),
                    reader_id,
                    source_offset: golem_common::model::durable_stream::StreamOffset::new(
                        OplogIndex::INITIAL,
                        0,
                    ),
                    consumer_read_ordinal: 0,
                },
            ),
        )
        .await
        .unwrap();

    let endpoint = streams
        .endpoint(handle, 0, SessionStreamRole::Input)
        .await
        .unwrap();
    assert!(endpoint.reader.is_none());
    let (drop_event_sink, mut drop_events) = mpsc::unbounded_channel();
    let mut projection = ExecutorProjectionStreams {
        capacity: 2,
        runtime_teardown: Arc::new(|| false),
        drop_event_sink,
        durable_receives: None,
        body_trap: None,
    };
    let mapped = projection
        .project_stream(
            SchemaValueStream::from_host_endpoint(endpoint),
            Some(ProjectionPlan {
                source_schema: SchemaGraph::anonymous(SchemaType::u32()),
                target_schema: SchemaGraph::anonymous(SchemaType::u32()),
                nodes: vec![ProjectionNode::Identity],
                root: 0,
            }),
        )
        .unwrap()
        .take_host_endpoint::<LiveStreamEndpoint>()
        .unwrap();
    let mut mapped = mapped.activate();
    let event = mapped.recv().await.unwrap();
    assert!(matches!(
        event.payload,
        LiveStreamEventPayload::Terminal {
            authored_by: StreamTerminalAuthor::Protocol,
            terminal: StreamTerminal::Failed(StreamError::Interrupted(ref message)),
        } if message == "durable stream source unavailable"
    ));
    tokio::task::yield_now().await;
    assert!(drop_events.try_recv().is_err());
}

#[test]
#[test_r::timeout("15s")]
async fn durable_projection_preserves_typed_outcomes_from_live_and_consumer_history() {
    use golem_schema::schema::IntoTypedSchemaValue;
    for authored_by in [
        StreamTerminalAuthor::Guest,
        StreamTerminalAuthor::Host,
        StreamTerminalAuthor::Protocol,
    ] {
        for terminal in [
            StreamTerminal::Finished,
            StreamTerminal::Failed(StreamError::Failed(
                (73u32, "rejected".to_string())
                    .into_typed_schema_value()
                    .unwrap()
                    .into(),
            )),
            StreamTerminal::Failed(StreamError::Trapped("trap".into())),
            StreamTerminal::Failed(StreamError::Cancelled),
            StreamTerminal::Failed(StreamError::Abandoned),
            StreamTerminal::Failed(StreamError::Interrupted("source unavailable".into())),
            StreamTerminal::Failed(StreamError::ResourceExhausted("memory".into())),
            StreamTerminal::ConsumerCancelled {
                details: Some("reader stopped".into()),
            },
        ] {
            let identity = identity();
            let oplog = Arc::new(TestOplog::default());
            let producer = DurableStreamStore::load(
                oplog.clone(),
                identity.environment_id,
                identity.agent_id,
                identity.fingerprint,
                None,
            )
            .await
            .unwrap();
            let handle = producer
                .register(
                    None,
                    registration(
                        &identity,
                        StreamRegistrationCoordinate::Root {
                            invocation_id: identity.invocation.clone(),
                            root_kind: StreamRootKind::MethodInput,
                            recursive_value_path: Vec::new(),
                        },
                        StreamSourceKind::AgentHostedInput,
                    ),
                )
                .await
                .unwrap()
                .value;
            producer
                .end(None, handle.stream_id, 0, authored_by, terminal.clone())
                .await
                .unwrap();
            let streams = open_local_session(
                producer,
                oplog.clone(),
                StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
                [StreamSessionMappingRecord {
                    transport_stream_id: 1,
                    handle: handle.clone(),
                    role: SessionStreamRole::Input,
                }],
            )
            .await
            .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
            let binding = streams.binding(1).unwrap();
            streams
                .append_record(
                    None,
                    StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                        format_version: DURABLE_STREAM_FORMAT_VERSION,
                        session_key: streams.session_reference.clone(),
                        mapping: binding,
                    }),
                )
                .await
                .unwrap();
            let mut recorded_length = None;
            for replay in [false, true] {
                let endpoint = streams
                    .endpoint(handle.clone(), 0, SessionStreamRole::Input)
                    .await
                    .unwrap();
                if replay {
                    assert!(
                        endpoint.reader.is_none(),
                        "terminal replay must not reopen the source"
                    );
                }
                let (drop_event_sink, mut drop_events) = mpsc::unbounded_channel();
                let mut projection = ExecutorProjectionStreams {
                    capacity: 1,
                    runtime_teardown: Arc::new(|| false),
                    drop_event_sink,
                    durable_receives: None,
                    body_trap: None,
                };
                let mut target = projection
                    .project_stream(
                        SchemaValueStream::from_host_endpoint(endpoint),
                        Some(ProjectionPlan {
                            source_schema: SchemaGraph::anonymous(SchemaType::u32()),
                            target_schema: SchemaGraph::anonymous(SchemaType::u32()),
                            nodes: vec![ProjectionNode::Identity],
                            root: 0,
                        }),
                    )
                    .unwrap()
                    .take_host_endpoint::<LiveStreamEndpoint>()
                    .unwrap()
                    .activate();
                assert_eq!(
                    target.recv().await.unwrap().payload,
                    LiveStreamEventPayload::Terminal {
                        authored_by,
                        terminal: terminal.clone(),
                    }
                );
                tokio::task::yield_now().await;
                assert!(drop_events.try_recv().is_err());
                let length = oplog.length().await.unwrap();
                if let Some(previous) = recorded_length.replace(length) {
                    assert_eq!(length, previous);
                }
            }
        }
    }
}

#[test]
async fn projected_durable_output_rematerializes_system_cancellation_as_permanent() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let source = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let output = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let streams = open_local_session(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [
            StreamSessionMappingRecord {
                transport_stream_id: 1,
                handle: source.clone(),
                role: SessionStreamRole::Input,
            },
            StreamSessionMappingRecord {
                transport_stream_id: 2,
                handle: output.clone(),
                role: SessionStreamRole::Output,
            },
        ],
    )
    .await
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog)));
    for transport_stream_id in [1, 2] {
        streams
            .append_record(
                None,
                StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: streams.session_reference.clone(),
                    mapping: streams.binding(transport_stream_id).unwrap(),
                }),
            )
            .await
            .unwrap();
    }
    let reader_id = streams
        .current_control_metadata()
        .await
        .unwrap()
        .reader_id(&streams.binding(1).unwrap())
        .unwrap();
    streams
        .append_record(
            None,
            StreamSessionRecord::SourceUnavailable(
                golem_common::base_model::durable_stream::StreamSourceUnavailableRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: streams.session_reference.clone(),
                    reader_id,
                    source_offset: StreamOffset::new(OplogIndex::INITIAL, 0),
                    consumer_read_ordinal: 0,
                },
            ),
        )
        .await
        .unwrap();

    let source_schema = SchemaGraph::anonymous(SchemaType::record(vec![NamedFieldType {
        name: "value".into(),
        body: SchemaType::u32(),
        metadata: MetadataEnvelope::default(),
    }]));
    let target_schema = SchemaGraph::anonymous(SchemaType::record(vec![NamedFieldType {
        name: "renamed".into(),
        body: SchemaType::u32(),
        metadata: MetadataEnvelope::default(),
    }]));
    let plan = ProjectionPlan {
        source_schema: source_schema.clone(),
        target_schema: target_schema.clone(),
        nodes: vec![
            ProjectionNode::Record {
                fields: vec![RecordFieldProjection {
                    target_name: "renamed".into(),
                    source_index: Some(0),
                    plan: Some(1),
                    default: None,
                }],
                discard: vec![],
            },
            ProjectionNode::Identity,
        ],
        root: 0,
    };
    let (drop_event_sink, _) = mpsc::unbounded_channel();
    let mut projection = ExecutorProjectionStreams {
        capacity: 2,
        runtime_teardown: Arc::new(|| false),
        drop_event_sink,
        durable_receives: None,
        body_trap: None,
    };
    let projected = projection
        .project_stream(
            SchemaValueStream::from_host_endpoint(
                streams
                    .endpoint(source, 0, SessionStreamRole::Input)
                    .await
                    .unwrap(),
            ),
            Some(plan),
        )
        .unwrap()
        .take_host_endpoint::<LiveStreamEndpoint>()
        .unwrap();
    let (nested_tx, _nested_rx) = mpsc::unbounded_channel();
    streams
        .drain_output(
            PendingOwnedStreamDrain {
                activity: None,
                handle: output.clone(),
                endpoint: projected,
                element_type: target_schema.root.clone(),
                role: SessionStreamRole::Output,
            },
            Arc::new(target_schema),
            nested_tx,
        )
        .await
        .unwrap();

    let mut committed = producer.catch_up(output.clone(), None).await.unwrap();
    let terminal = committed.next().await.unwrap().unwrap();
    assert!(matches!(
        terminal.payload,
        CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Failed(
            StreamError::Interrupted(ref details)
        )) if details.contains("durable stream source unavailable")
    ));
    let event = DurableInputProducer::new(
        streams
            .endpoint(output.clone(), 0, SessionStreamRole::Output)
            .await
            .unwrap(),
    )
    .receive_value(None)
    .await
    .unwrap();
    assert!(matches!(event, Some(DurableInputEvent::Terminal {
        authored_by: StreamTerminalAuthor::Protocol,
        terminal: StreamTerminal::Failed(StreamError::Interrupted(ref details)),
    }) if details == "durable stream source unavailable"));
    assert!(
        streams
            .has_journaled_consumer_terminal(&StreamSessionMappingRecord {
                transport_stream_id: 2,
                handle: output,
                role: SessionStreamRole::Output,
            })
            .await
            .unwrap(),
        "producer-authored cancellation must be retained in the consumer journal"
    );
}

#[test]
async fn mapped_durable_target_drop_cancels_once_and_teardown_suppresses_cancel() {
    for teardown in [false, true] {
        let identity = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let handle = producer
            .register(
                None,
                registration(
                    &identity,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: identity.invocation.clone(),
                        root_kind: StreamRootKind::MethodInput,
                        recursive_value_path: Vec::new(),
                    },
                    StreamSourceKind::AgentHostedInput,
                ),
            )
            .await
            .unwrap()
            .value;
        let session_key = StreamRegistrationInvocation::Local(identity.invocation.idempotency_key);
        let binding = persist_local_mapping(
            &producer,
            session_key.clone(),
            &StreamSessionMappingRecord {
                transport_stream_id: 1,
                handle: handle.clone(),
                role: SessionStreamRole::Input,
            },
        )
        .await;
        let streams = StreamSession::open(producer, oplog, session_key, [binding])
            .await
            .unwrap();
        let (drop_event_sink, mut drop_events) = mpsc::unbounded_channel();
        let mut projection = ExecutorProjectionStreams {
            capacity: 2,
            runtime_teardown: Arc::new(move || teardown),
            drop_event_sink,
            durable_receives: None,
            body_trap: None,
        };
        let target = projection
            .project_stream(
                SchemaValueStream::from_host_endpoint(
                    streams
                        .endpoint(handle, 0, SessionStreamRole::Input)
                        .await
                        .unwrap(),
                ),
                Some(ProjectionPlan {
                    source_schema: SchemaGraph::anonymous(SchemaType::u32()),
                    target_schema: SchemaGraph::anonymous(SchemaType::u32()),
                    nodes: vec![ProjectionNode::Identity],
                    root: 0,
                }),
            )
            .unwrap()
            .take_host_endpoint::<LiveStreamEndpoint>()
            .unwrap();
        drop(target);
        if teardown {
            assert!(
                tokio::time::timeout(Duration::from_millis(20), drop_events.recv())
                    .await
                    .is_err()
            );
        } else {
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(1), drop_events.recv())
                    .await
                    .unwrap()
                    .unwrap(),
                DropEvent::CancelDroppedDurableInput { .. }
            ));
            assert!(drop_events.try_recv().is_err());
        }
    }
}

#[test]
#[test_r::timeout("30s")]
async fn projected_durable_store_loss_only_publishes_a_selected_body_trap() {
    for (grant, trapped, later_body) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (false, false, true),
        (true, false, true),
    ] {
        let identity = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let handle = producer
            .register(
                None,
                registration(
                    &identity,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: identity.invocation.clone(),
                        root_kind: StreamRootKind::MethodInput,
                        recursive_value_path: Vec::new(),
                    },
                    StreamSourceKind::AgentHostedInput,
                ),
            )
            .await
            .unwrap()
            .value;
        let key = StreamRegistrationInvocation::Local(identity.invocation.idempotency_key);
        let binding = persist_local_mapping(
            &producer,
            key.clone(),
            &StreamSessionMappingRecord {
                transport_stream_id: 1,
                handle: handle.clone(),
                role: SessionStreamRole::Input,
            },
        )
        .await;
        let streams = StreamSession::open(producer.clone(), oplog.clone(), key, [binding])
            .await
            .unwrap();
        let before = oplog.current_oplog_index().await;
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let (drop_event_sink, mut drop_events) = mpsc::unbounded_channel();
        let mut body = crate::durable_host::stream_outcome::InvocationProducers::default();
        let mut projection = ExecutorProjectionStreams {
            capacity: 1,
            runtime_teardown: Arc::new(|| false),
            drop_event_sink,
            durable_receives: Some(sender),
            body_trap: Some(body.projection_trap()),
        };
        let target = projection
            .project_stream(
                SchemaValueStream::from_host_endpoint(
                    streams
                        .endpoint(handle.clone(), 0, SessionStreamRole::Input)
                        .await
                        .unwrap(),
                ),
                Some(ProjectionPlan {
                    source_schema: SchemaGraph::anonymous(SchemaType::u32()),
                    target_schema: SchemaGraph::anonymous(SchemaType::u32()),
                    nodes: vec![ProjectionNode::Identity],
                    root: 0,
                }),
            )
            .unwrap()
            .take_host_endpoint::<LiveStreamEndpoint>()
            .unwrap();
        let lifecycle = target.lifecycle();
        let mut target = target.activate();
        let request = receiver.recv().await.unwrap();
        assert!(request.opens_source);
        let (guard, live_calls) = receive_guard_counts();
        if later_body {
            body.settle(Ok(()));
            body.settle(Err("a later body trapped".into()));
        }
        if grant {
            assert!(request.result.send(Ok(guard)).is_ok());
            if trapped {
                body.settle(Err("projection body trapped".into()));
            }
            if !trapped {
                assert!(
                    tokio::time::timeout(Duration::from_millis(20), target.recv())
                        .await
                        .is_err()
                );
                assert_eq!(live_calls.load(Ordering::Acquire), 1);
            }
        } else {
            drop(guard);
            if trapped {
                body.settle(Err("projection body trapped".into()));
            }
            // Lose the request before its dispatcher: this must also abort, not publish an error.
            drop(request);
        }
        if grant {
            drop(receiver);
        }
        if trapped {
            let event = target.recv().await.unwrap();
            assert_eq!(event.terminal_origin, Some(StreamTerminalOrigin::Control));
            assert_eq!(
                event.payload,
                LiveStreamEventPayload::Terminal {
                    authored_by: StreamTerminalAuthor::Host,
                    terminal: StreamTerminal::Failed(StreamError::Trapped(
                        "projection body trapped".into()
                    )),
                }
            );
        } else {
            lifecycle.cancelled().await;
            assert!(
                tokio::time::timeout(Duration::from_millis(20), target.recv())
                    .await
                    .is_err()
            );
        }
        assert_eq!(live_calls.load(Ordering::Acquire), 0);
        assert!(drop_events.try_recv().is_err());
        assert_eq!(oplog.current_oplog_index().await, before);
        assert!(
            producer
                .export_fork_snapshot(&handle)
                .await
                .unwrap()
                .terminal
                .is_none()
        );
    }
}

#[test]
async fn resume_cursors_cannot_name_input_streams() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let streams = StreamSession::new(
        producer,
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [StreamSessionMappingRecord {
            transport_stream_id: 1,
            handle: handle.clone(),
            role: SessionStreamRole::Input,
        }],
    );

    let error = streams
        .validate_resume_cursors(&[golem_common::model::durable_stream::StreamResumeCursor {
            stream_id: handle.stream_id,
            last_observed_offset: None,
        }])
        .await
        .unwrap_err();
    assert!(error.contains("no output mapping"));
}

#[test]
async fn output_resume_cursor_is_not_shadowed_by_same_handle_input_mapping() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let cursor = golem_common::model::durable_stream::StreamResumeCursor {
        stream_id: handle.stream_id,
        last_observed_offset: None,
    };

    for _ in 0..32 {
        let streams = StreamSession::new(
            producer.clone(),
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [
                StreamSessionMappingRecord {
                    transport_stream_id: 1,
                    handle: handle.clone(),
                    role: SessionStreamRole::Input,
                },
                StreamSessionMappingRecord {
                    transport_stream_id: 2,
                    handle: handle.clone(),
                    role: SessionStreamRole::Output,
                },
            ],
        );
        assert!(
            streams
                .validate_resume_cursors(std::slice::from_ref(&cursor))
                .await
                .is_ok(),
            "the output mapping must authorize its cursor regardless of the same handle's input mapping"
        );
    }
}

#[test]
async fn detach_resume_and_takeover_advance_authority_and_fence_old_epochs() {
    let identity = identity();
    let attachment_id = AttachmentId::primary(
        identity.environment_id,
        &identity.agent_id,
        &identity.invocation.idempotency_key,
    )
    .unwrap();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 7,
        handle: handle.clone(),
        role: SessionStreamRole::ToolStdin,
    };
    let output_handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let start_attempt_id = AttemptId::fresh();
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Prepared(StreamSessionPreparedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                public_session_id: identity.invocation.idempotency_key.to_string(),
                route_scope: None,
                session_key: identity.invocation.idempotency_key,
                expiry_policy: StreamSessionExpiryPolicy::None,
                expiry_deadline_millis: None,
                attempt: StartAttemptDescriptor {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: identity.invocation.clone(),
                    attachment_id,
                    expected_callee_fingerprint: identity.fingerprint,
                    attempt_id: start_attempt_id,
                    invocation: PersistedStreamInvocationDescriptor {
                        format_version: DURABLE_STREAM_FORMAT_VERSION,
                        session_key: identity.invocation.clone(),
                        target_component_revision: ComponentRevision::INITIAL,
                        target: PersistedInvocationTarget::AgentMethod {
                            method_name: "consume".to_string(),
                        },
                        invocation_value: vec![1],
                        stream_handles: vec![handle.clone()],
                        execution_config: vec![2],
                        effective_identity: vec![3],
                    },
                    effective_identity: vec![3],
                    live_join_buffer_events: 8,
                },
                stream_mappings: vec![StreamBindingRecord::foreign(&mapping)],
            }),
        )
        .await
        .unwrap();
    let pending_invocation_oplog_index = oplog
        .add(OplogEntry::pending_agent_invocation(
            None,
            identity.invocation.idempotency_key,
            Box::new(InvocationRequestOperation::SaveSnapshot),
            OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::SaveSnapshot {
                caller: golem_common::model::caller::Caller::anonymous(),
            })),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
            Default::default(),
            true,
            None,
        ))
        .await
        .unwrap();
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Attached(StreamSessionAttachedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: identity.invocation.idempotency_key,
                acceptance: oplog.session_acceptance(&identity.invocation.idempotency_key),
                attachment_id,
                attempt_id: start_attempt_id,
                epoch: 1,
                pending_invocation_oplog_index,
            }),
        )
        .await
        .unwrap();
    let streams_for = async |epoch, attempt_id| {
        open_local_session(
            producer.clone(),
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [
                StreamSessionMappingRecord {
                    transport_stream_id: 7,
                    handle: handle.clone(),
                    role: SessionStreamRole::ToolStdin,
                },
                StreamSessionMappingRecord {
                    transport_stream_id: 8,
                    handle: output_handle.clone(),
                    role: SessionStreamRole::ToolStderr,
                },
            ],
        )
        .await
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())))
        .with_attachment(epoch, attempt_id)
    };
    let attempt = |operation, expected_epoch, attempt_id| ResumeAttemptDescriptor {
        format_version: DURABLE_STREAM_FORMAT_VERSION,
        operation,
        session_key: identity.invocation.clone(),
        attachment_id,
        expected_callee_fingerprint: identity.fingerprint,
        attempt_id,
        expected_epoch,
        effective_identity: vec![3],
        cursors: Vec::new(),
        live_join_buffer_events: 8,
    };

    let epoch1 = streams_for(1, start_attempt_id).await;
    epoch1.ensure_current_attachment().await.unwrap();
    // Exhaust admission before a resume enters, then let the admitted operations take the
    // session lock. A resume that holds that lock while waiting for admission deadlocks.
    let barrier = Arc::new(tokio::sync::Barrier::new(17));
    let (entered, mut admissions) = tokio::sync::mpsc::channel(16);
    let mut operations = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let producer = producer.clone();
        let session = epoch1.clone();
        let barrier = barrier.clone();
        let entered = entered.clone();
        operations.spawn(async move {
            producer
                .run_admitted(None, 0, true, move |_, _admission| async move {
                    entered.send(()).await.unwrap();
                    barrier.wait().await;
                    let _guard = session.session_lock.lock().await;
                    session.ensure_current_attachment().await
                })
                .await
        });
    }
    for _ in 0..16 {
        admissions.recv().await.unwrap();
    }
    let blocked_resume = epoch1.commit_resume_attempt(StreamSessionResumeAttemptRecord {
        format_version: DURABLE_STREAM_FORMAT_VERSION,
        session_key: identity.invocation.idempotency_key,
        attempt: attempt(StreamResumeOperation::Resume, 0, AttemptId::fresh()),
        accepted_epoch: 1,
    });
    tokio::pin!(blocked_resume);
    assert!(futures::poll!(&mut blocked_resume).is_pending());
    barrier.wait().await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (resume, ()) = tokio::join!(&mut blocked_resume, async {
            while let Some(result) = operations.join_next().await {
                result.unwrap().unwrap();
            }
        });
        assert!(resume.unwrap_err().contains("StaleEpoch"));
    })
    .await
    .expect("resume and admitted session operations must not deadlock");
    assert!(epoch1.detach_current().await.unwrap());
    assert!(epoch1.ensure_current_attachment().await.is_err());
    producer
        .write_items(
            None,
            output_handle.stream_id,
            0,
            StreamItemsPayload::Values(vec![
                ProtoSchemaValue::try_from(SchemaValue::U32(42))
                    .unwrap()
                    .encode_to_vec(),
            ]),
        )
        .await
        .unwrap();
    let after_detach = oplog.current_oplog_index().await;
    assert!(!epoch1.detach_current().await.unwrap());
    assert_eq!(oplog.current_oplog_index().await, after_detach);

    for (operation, expected_epoch, accepted_epoch, expected_error) in [
        (
            StreamResumeOperation::Takeover,
            1,
            2,
            "InvalidAttachmentState",
        ),
        (StreamResumeOperation::Resume, 0, 1, "StaleEpoch"),
        (StreamResumeOperation::Resume, 2, 3, "InvalidEpoch"),
    ] {
        let error = epoch1
            .commit_resume_attempt(StreamSessionResumeAttemptRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: identity.invocation.idempotency_key,
                attempt: attempt(operation, expected_epoch, AttemptId::fresh()),
                accepted_epoch,
            })
            .await
            .unwrap_err();
        assert!(error.contains(expected_error), "unexpected error: {error}");
        assert_eq!(oplog.current_oplog_index().await, after_detach);
    }

    let resume_attempt_id = AttemptId::fresh();
    epoch1
        .commit_resume_attempt(StreamSessionResumeAttemptRecord {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            session_key: identity.invocation.idempotency_key,
            attempt: attempt(StreamResumeOperation::Resume, 1, resume_attempt_id),
            accepted_epoch: 2,
        })
        .await
        .unwrap();
    let epoch2 = streams_for(2, resume_attempt_id).await;
    epoch2.ensure_current_attachment().await.unwrap();
    assert!(epoch1.ensure_current_attachment().await.is_err());
    let guest = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    assert_eq!(guest.reader_epoch().await.unwrap(), 2);
    assert_eq!(epoch1.reader_epoch().await.unwrap(), 1);
    assert!(
        epoch1
            .validate_frame(
                7,
                Some(handle.stream_id.0.into()),
                1,
                SessionStreamRole::Input,
            )
            .await
            .unwrap_err()
            .contains("StaleEpoch")
    );
    let before_stale_cancellation = oplog.current_oplog_index().await;
    let error = epoch1
        .cancel_stream(
            7,
            producer_interruption(
                SessionStreamRole::Input,
                "deferred cancellation from the old attachment",
            ),
            None,
        )
        .await
        .unwrap_err();
    assert!(error.contains("StaleEpoch"), "unexpected error: {error}");
    assert_eq!(oplog.current_oplog_index().await, before_stale_cancellation);
    let before_old_detach = oplog.current_oplog_index().await;
    assert!(!epoch1.detach_current().await.unwrap());
    assert_eq!(oplog.current_oplog_index().await, before_old_detach);

    let takeover_attempt_id = AttemptId::fresh();
    let epoch2_monitor = epoch2.clone();
    let epoch2_revoked =
        tokio::spawn(async move { epoch2_monitor.wait_for_attachment_revocation().await });
    epoch2
        .commit_resume_attempt(StreamSessionResumeAttemptRecord {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            session_key: identity.invocation.idempotency_key,
            attempt: attempt(StreamResumeOperation::Takeover, 2, takeover_attempt_id),
            accepted_epoch: 3,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), epoch2_revoked)
        .await
        .expect("idle attachment did not observe takeover revocation")
        .unwrap()
        .unwrap();
    let epoch3 = streams_for(3, takeover_attempt_id).await;
    epoch3.ensure_current_attachment().await.unwrap();
    assert!(epoch2.ensure_current_attachment().await.is_err());
    epoch3
        .validate_frame(
            7,
            Some(handle.stream_id.0.into()),
            3,
            SessionStreamRole::Input,
        )
        .await
        .unwrap();

    epoch3
        .cancel_stream(
            7,
            consumer_cancellation(SessionStreamRole::Output, None),
            Some(3),
        )
        .await
        .expect_err("tool stdin must reject output cancellation");
    epoch3
        .cancel_stream(
            8,
            producer_interruption(SessionStreamRole::Input, "explicit input cancellation"),
            Some(3),
        )
        .await
        .expect_err("tool stderr must reject input cancellation");
    epoch3
        .cancel_stream(
            7,
            producer_interruption(SessionStreamRole::Input, "explicit input cancellation"),
            Some(3),
        )
        .await
        .unwrap();
    epoch3
        .cancel_stream(
            8,
            consumer_cancellation(
                SessionStreamRole::Output,
                Some("guest dropped output readable end".to_string()),
            ),
            Some(3),
        )
        .await
        .unwrap();

    let after_cancellations = oplog.current_oplog_index().await;
    epoch3
        .cancel_stream(
            7,
            producer_interruption(SessionStreamRole::Input, "explicit input cancellation"),
            Some(3),
        )
        .await
        .unwrap();
    epoch3
        .cancel_stream(
            8,
            consumer_cancellation(
                SessionStreamRole::Output,
                Some("guest dropped output readable end".to_string()),
            ),
            Some(3),
        )
        .await
        .unwrap();
    assert_eq!(oplog.current_oplog_index().await, after_cancellations);

    let current = oplog.current_oplog_index().await;
    let mut intent_indexes = HashMap::new();
    let mut terminal_indexes = HashMap::new();
    for (index, entry) in oplog
        .read_exact(TEST_READ, OplogIndex::INITIAL, current.as_u64())
        .await
        .unwrap()
    {
        match entry {
            OplogEntry::StreamSession { record, .. } => {
                if let StreamSessionRecord::ConsumerCancelIntent(record) =
                    epoch3.download_record(record).await.unwrap()
                {
                    intent_indexes.insert(record.source, (index, record.cancellation));
                }
            }
            OplogEntry::StreamTerminal { record, .. } => {
                let record = oplog.download_payload(record).await.unwrap();
                terminal_indexes.insert(
                    record.stream_id,
                    (index, record.authored_by, record.terminal),
                );
            }
            _ => {}
        }
    }
    for (handle, transport_stream_id, session_role, expected) in [
        (
            &handle,
            7,
            SessionStreamRole::ToolStdin,
            producer_interruption(SessionStreamRole::Input, "explicit input cancellation"),
        ),
        (
            &output_handle,
            8,
            SessionStreamRole::ToolStderr,
            consumer_cancellation(
                SessionStreamRole::Output,
                Some("guest dropped output readable end".to_string()),
            ),
        ),
    ] {
        let source = producer
            .local_binding(transport_stream_id, handle, session_role)
            .await
            .unwrap()
            .source;
        let (intent_index, intent_cancellation) = &intent_indexes[&source];
        let (_, (terminal_index, terminal_role, terminal_reason)) = terminal_indexes
            .iter()
            .find(|(_, (_, _, terminal))| *terminal == expected.terminal)
            .expect("missing terminal for expected cancellation");
        assert!(intent_index < terminal_index);
        assert_eq!(*intent_cancellation, expected);
        assert_eq!(*terminal_role, expected.authored_by);
        assert_eq!(*terminal_reason, expected.terminal);
    }
}

#[test]
async fn nested_consumer_mappings_preserve_the_parent_input_or_output_role() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let mut roots = Vec::new();
    let mut nested_handles = Vec::new();
    for (root_kind, role) in [
        (StreamRootKind::MethodInput, SessionStreamRole::Input),
        (StreamRootKind::MethodResult, SessionStreamRole::Output),
    ] {
        let mut root_request = registration(
            &identity,
            StreamRegistrationCoordinate::Root {
                invocation_id: identity.invocation.clone(),
                root_kind,
                recursive_value_path: Vec::new(),
            },
            match role.direction() {
                SessionStreamRole::Input => StreamSourceKind::AgentHostedInput,
                SessionStreamRole::Output => StreamSourceKind::InvocationOutput,
                SessionStreamRole::ToolStdin
                | SessionStreamRole::ToolStdout
                | SessionStreamRole::ToolStderr => unreachable!(),
            },
        );
        root_request.session_mapping = Some(StreamSessionMapping {
            session_key: identity.invocation.clone(),
            attachment_id: AttachmentId::primary(
                identity.environment_id,
                &identity.agent_id,
                &identity.invocation.idempotency_key,
            )
            .unwrap(),
            role,
        });
        let root = producer.register(None, root_request).await.unwrap().value;
        let nested_request = registration(
            &identity,
            StreamRegistrationCoordinate::Nested {
                parent_stream_id: root.stream_id,
                parent_producer_sequence: 0,
                recursive_value_path: Vec::new(),
            },
            StreamSourceKind::Nested,
        );
        producer
            .write_items_with_nested(
                None,
                root.stream_id,
                0,
                StreamItemsPayload::Values(vec![
                    ProtoSchemaValue {
                        value: Some(schema_value::Value::StreamReference(
                            SchemaValueStreamReference { stream_id: 0 },
                        )),
                    }
                    .encode_to_vec(),
                ]),
                vec![nested_request],
            )
            .await
            .unwrap();
        let nested = producer.nested_handles(root.stream_id, 0).await.unwrap()[0].clone();
        roots.push((role, root));
        nested_handles.push((role, nested));
    }

    let mappings = roots
        .iter()
        .enumerate()
        .map(|(index, (role, handle))| StreamSessionMappingRecord {
            transport_stream_id: index as u64,
            handle: handle.clone(),
            role: *role,
        })
        .collect::<Vec<_>>();
    let mut bindings = Vec::new();
    for mapping in &mappings {
        bindings.push(
            persist_local_mapping(
                &producer,
                StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
                mapping,
            )
            .await,
        );
    }
    let streams = StreamSession::open(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        bindings,
    )
    .await
    .unwrap()
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
    for (role, root) in &roots {
        let mut consumer =
            DurableInputProducer::new(streams.endpoint(root.clone(), 0, *role).await.unwrap());
        consumer.begin_receive();
        let read = consumer.pending.take().unwrap().await.unwrap();
        assert!(!read.journaled);
        assert!(read.event.is_some());
        assert_eq!(read.endpoints.len(), 1);
    }

    let mut persisted_roles = HashMap::new();
    let mut mapping_records = 0;
    let current = oplog.current_oplog_index().await;
    for (index, entry) in oplog
        .read_exact(TEST_READ, OplogIndex::INITIAL, current.as_u64())
        .await
        .unwrap()
    {
        let OplogEntry::StreamSession { record, .. } = entry else {
            continue;
        };
        let record = streams.download_record(record).await.unwrap();
        if matches!(record, StreamSessionRecord::Mapping(_)) {
            mapping_records += 1;
        }
        if let StreamSessionRecord::ConsumerItemValue(record) = record
            && let [mapping] = record.recursive_mappings.as_slice()
        {
            assert_eq!(
                streams
                    .current_control_metadata()
                    .await
                    .unwrap()
                    .reader_id(mapping)
                    .unwrap(),
                LocalStreamReaderId {
                    introducing_oplog_index: index,
                    binding_slot: 0
                },
                "the containing value must introduce its nested reader atomically",
            );
            let binding = streams
                .current_control_metadata()
                .await
                .unwrap()
                .reader_binding(record.reader_id)
                .unwrap()
                .clone();
            let StreamRecordReference::Local(_) = binding.source else {
                panic!("locally registered nested stream lost its local provenance");
            };
            let materialized = producer.materialize_binding(&binding).await.unwrap();
            persisted_roles.insert(materialized.handle.stream_id, mapping.role);
        }
    }
    assert_eq!(
        mapping_records,
        roots.len(),
        "only roots need separate Mapping records"
    );
    for ((role, root), (_, nested)) in roots.iter().zip(&nested_handles) {
        assert_eq!(persisted_roles.get(&root.stream_id), Some(role));
        assert!(streams.mapping_for_handle(nested, *role).is_some());
    }

    let restarted = open_local_session(
        producer,
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        roots
            .iter()
            .enumerate()
            .map(|(index, (role, handle))| StreamSessionMappingRecord {
                transport_stream_id: index as u64,
                handle: handle.clone(),
                role: *role,
            }),
    )
    .await;
    restarted.recover_session_mappings().await.unwrap();
    for (role, nested) in nested_handles {
        assert!(restarted.mapping_for_handle(&nested, role).is_some());
        assert!(
            restarted
                .mapping_for_handle(
                    &nested,
                    match role.direction() {
                        SessionStreamRole::Input => SessionStreamRole::Output,
                        SessionStreamRole::Output => SessionStreamRole::Input,
                        SessionStreamRole::ToolStdin
                        | SessionStreamRole::ToolStdout
                        | SessionStreamRole::ToolStderr => unreachable!(),
                    },
                )
                .is_none()
        );
    }
}

#[test]
async fn forwarded_topology_is_committed_before_visibility_and_replays_exactly() {
    let consumer = identity();
    let producer_identity = TestIdentity {
        environment_id: EnvironmentId(Uuid::from_u128(21)),
        agent_id: AgentId::from_parts(7, 2),
        fingerprint: AgentFingerprint(Uuid::from_u128(23)),
        invocation: StreamInvocationId {
            callee_environment_id: EnvironmentId(Uuid::from_u128(21)),
            callee: AgentId::from_parts(7, 2),
            callee_fingerprint: AgentFingerprint(Uuid::from_u128(23)),
            idempotency_key: uuid::Uuid::from_u128(405).into(),
        },
    };
    let producer_oplog = Arc::new(TestOplog::default());
    let remote_producer = DurableStreamStore::load(
        producer_oplog.clone(),
        producer_identity.environment_id,
        producer_identity.agent_id,
        producer_identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = remote_producer
        .register(
            None,
            registration(
                &producer_identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: producer_identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let consumer_oplog = Arc::new(TestOplog::default());
    let consumer_producer = DurableStreamStore::load(
        consumer_oplog.clone(),
        consumer.environment_id,
        consumer.agent_id,
        consumer.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        consumer_producer.clone(),
        consumer_oplog.clone(),
        StreamRegistrationInvocation::Local(consumer.invocation.idempotency_key),
        [],
    )
    .with_consumer_journal(Arc::new(TestConsumerJournal(consumer_oplog.clone())))
    .with_rpc(Arc::new(AttachedProducerRpc {
        producer: remote_producer.clone(),
        cancellation_owner: None,
        stall_next_cancel: Default::default(),
        scripted_reads: Mutex::default(),
        pending_read: Mutex::default(),
        read_requests: Mutex::default(),
    }))
    .with_auth_ctx(Arc::new(AuthCtx::System));
    let attachment = StreamAttachmentKey {
        attachment_id: AttachmentId::primary(
            consumer.environment_id,
            &consumer.agent_id,
            &consumer.invocation.idempotency_key,
        )
        .unwrap(),
        stream_id: handle.stream_id,
        epoch: 1,
        session_key: consumer.invocation.clone(),
        producer_environment_id: producer_identity.environment_id,
        producer: producer_identity.agent_id,
        expected_producer_fingerprint: producer_identity.fingerprint,
        consumer_environment_id: consumer.environment_id,
        consumer: consumer.agent_id,
        expected_consumer_fingerprint: consumer.fingerprint,
        consumer_invocation: consumer.invocation.clone(),
    };
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 17,
        handle: handle.clone(),
        role: SessionStreamRole::Input,
    };
    let attempt_id = AttemptId::fresh();
    streams
        .append_record(
            None,
            StreamSessionRecord::Prepared(StreamSessionPreparedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                public_session_id: consumer.invocation.idempotency_key.to_string(),
                route_scope: None,
                session_key: consumer.invocation.idempotency_key,
                expiry_policy: StreamSessionExpiryPolicy::None,
                expiry_deadline_millis: None,
                attempt: StartAttemptDescriptor {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: consumer.invocation.clone(),
                    attachment_id: attachment.attachment_id,
                    expected_callee_fingerprint: consumer.fingerprint,
                    attempt_id,
                    invocation: PersistedStreamInvocationDescriptor {
                        format_version: DURABLE_STREAM_FORMAT_VERSION,
                        session_key: consumer.invocation.clone(),
                        target_component_revision: ComponentRevision::INITIAL,
                        target: PersistedInvocationTarget::AgentMethod {
                            method_name: "forward".to_string(),
                        },
                        invocation_value: vec![1],
                        stream_handles: vec![handle.clone()],
                        execution_config: vec![2],
                        effective_identity: vec![3],
                    },
                    effective_identity: vec![3],
                    live_join_buffer_events: 8,
                },
                stream_mappings: vec![StreamBindingRecord::foreign(&mapping)],
            }),
        )
        .await
        .unwrap();
    let pending_invocation_oplog_index = consumer_oplog
        .add(OplogEntry::pending_agent_invocation(
            None,
            consumer.invocation.idempotency_key,
            Box::new(InvocationRequestOperation::SaveSnapshot),
            OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::SaveSnapshot {
                caller: golem_common::model::caller::Caller::anonymous(),
            })),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
            Default::default(),
            true,
            None,
        ))
        .await
        .unwrap();
    streams
        .append_record(
            None,
            StreamSessionRecord::Attached(
                golem_common::base_model::durable_stream::StreamSessionAttachedRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: consumer.invocation.idempotency_key,
                    acceptance: consumer_oplog
                        .session_acceptance(&consumer.invocation.idempotency_key),
                    attachment_id: attachment.attachment_id,
                    attempt_id,
                    epoch: 1,
                    pending_invocation_oplog_index,
                },
            ),
        )
        .await
        .unwrap();
    let streams = streams.with_attachment(1, attempt_id);
    remote_producer
        .prepare_attachment(attachment.clone(), 100)
        .await
        .unwrap();
    assert!(streams.handle(17).is_none());
    streams
        .activate_forwarded_mapping(
            attachment.clone(),
            mapping.clone(),
            remote_producer.clone(),
            110,
        )
        .await
        .unwrap();
    assert_eq!(streams.handle(17), Some(handle.clone()));
    assert_eq!(
        StreamAttachmentConsumerProbe::status(&streams, &attachment)
            .await
            .unwrap(),
        ConsumerAttachmentStatus::Active
    );
    let output_mapping = StreamSessionMappingRecord {
        transport_stream_id: 18,
        handle: handle.clone(),
        role: SessionStreamRole::Output,
    };
    streams
        .activate_forwarded_mapping(
            attachment.clone(),
            output_mapping.clone(),
            remote_producer.clone(),
            112,
        )
        .await
        .unwrap();
    assert_eq!(streams.handle(18), Some(handle.clone()));
    assert!(
        streams
            .validate_frame(
                18,
                Some(handle.stream_id.0.into()),
                1,
                SessionStreamRole::Input,
            )
            .await
            .is_err()
    );
    assert!(
        streams
            .validate_frame(
                17,
                Some(handle.stream_id.0.into()),
                1,
                SessionStreamRole::Output,
            )
            .await
            .is_err()
    );
    assert_eq!(
        StreamAttachmentConsumerProbe::status_exact(&streams, &attachment, Some(&output_mapping),)
            .await
            .unwrap(),
        ConsumerAttachmentStatus::Active
    );
    assert!(streams.input_high_waters().await.unwrap().is_empty());
    assert!(
        remote_producer
            .read_attached_segment(&attachment, &handle, 111, None, None)
            .await
            .unwrap()
            .is_empty()
    );
    let consumer_length = consumer_oplog.current_oplog_index().await;
    let producer_length = producer_oplog.current_oplog_index().await;
    streams
        .activate_forwarded_mapping(
            attachment.clone(),
            mapping.clone(),
            remote_producer.clone(),
            120,
        )
        .await
        .unwrap();
    assert_eq!(consumer_oplog.current_oplog_index().await, consumer_length);
    assert_eq!(producer_oplog.current_oplog_index().await, producer_length);

    for _ in 0..2050 {
        consumer_oplog
            .add(OplogEntry::interrupted())
            .await
            .expect("oplog write");
    }
    assert_eq!(
        streams
            .topology_state(&attachment, Some(&mapping))
            .await
            .unwrap(),
        ConsumerAttachmentStatus::Active
    );
    consumer_oplog.take_read_ranges();
    assert_eq!(
        streams
            .topology_state(&attachment, Some(&mapping))
            .await
            .unwrap(),
        ConsumerAttachmentStatus::Active
    );
    streams.validate_topology_complete().await.unwrap();
    assert!(
        consumer_oplog.take_read_ranges().is_empty(),
        "warm topology checks must not revisit unrelated history"
    );

    let mut projection = streams.current_control_metadata().await.unwrap().clone();
    let initial_size = golem_common::serialization::serialize(&projection)
        .unwrap()
        .len();
    let mut resumed_attachment = attachment.clone();
    for epoch in 2..1002 {
        resumed_attachment.epoch = epoch;
        projection.apply(
            OplogIndex::from_u64(10_000 + epoch * 2),
            &consumer.invocation,
            &StreamSessionRecord::TopologyPrepared(StreamTopologyPreparedRecord {
                format_version: 1,
                session_key: consumer.invocation.clone(),
                attachment: resumed_attachment.clone(),
                mapping: mapping.clone(),
            }),
            consumer.environment_id,
            &consumer.agent_id,
            consumer.fingerprint,
        );
        assert_eq!(
            projection
                .topology_status(&resumed_attachment, Some(&mapping))
                .unwrap(),
            ConsumerAttachmentStatus::Prepared
        );
        projection.apply(
            OplogIndex::from_u64(10_001 + epoch * 2),
            &consumer.invocation,
            &StreamSessionRecord::TopologyActivated(StreamTopologyActivatedRecord {
                format_version: 1,
                session_key: consumer.invocation.clone(),
                attachment: resumed_attachment.clone(),
                mapping: mapping.clone(),
            }),
            consumer.environment_id,
            &consumer.agent_id,
            consumer.fingerprint,
        );
        assert_eq!(
            projection
                .topology_status(&resumed_attachment, Some(&mapping))
                .unwrap(),
            ConsumerAttachmentStatus::Active
        );
    }
    assert_eq!(
        projection
            .topology_status(&attachment, Some(&mapping))
            .unwrap(),
        ConsumerAttachmentStatus::EpochMismatch
    );
    assert!(
        projection.topology_is_valid(),
        "successive epochs for the same attachment slot are not conflicting topology"
    );
    assert!(
        golem_common::serialization::serialize(&projection)
            .unwrap()
            .len()
            < initial_size + 1024,
        "topology metadata must not grow with resume count"
    );

    let mut conflicting = projection.clone();
    let mut conflicting_attachment = resumed_attachment.clone();
    conflicting_attachment.expected_consumer_fingerprint = AgentFingerprint::new();
    conflicting.apply(
        OplogIndex::from_u64(20_000),
        &consumer.invocation,
        &StreamSessionRecord::TopologyPrepared(StreamTopologyPreparedRecord {
            format_version: 1,
            session_key: consumer.invocation.clone(),
            attachment: conflicting_attachment,
            mapping: mapping.clone(),
        }),
        consumer.environment_id,
        &consumer.agent_id,
        consumer.fingerprint,
    );
    assert!(
        conflicting
            .topology_status(&resumed_attachment, Some(&mapping))
            .is_err(),
        "a conflicting same-epoch identity must not leave the old topology active"
    );

    remote_producer
        .write_items(
            None,
            handle.stream_id,
            0,
            StreamItemsPayload::Values(vec![
                ProtoSchemaValue::try_from(SchemaValue::U32(42))
                    .unwrap()
                    .encode_to_vec(),
            ]),
        )
        .await
        .unwrap();
    remote_producer
        .end(
            None,
            handle.stream_id,
            1,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();
    let (responses, mut response_stream) = InvocationSessionSender::channel(2);
    assert!(
        streams
            .pump_output_stream_from(18, handle.clone(), None, &responses)
            .await
            .unwrap()
            .is_empty()
    );
    let Some(invocation_response::Response::OutputItem(item)) =
        response_stream.recv().await.unwrap().unwrap().response
    else {
        panic!("forwarded output must be read through its attached producer")
    };
    assert_eq!(item.transport_stream_id, 18);
    assert_eq!(item.producer_sequence, 0);
    let Some(invocation_response::Response::StreamEnd(end)) =
        response_stream.recv().await.unwrap().unwrap().response
    else {
        panic!("forwarded output terminal must be read through its attached producer")
    };
    assert_finished_output_end(&end);
    assert_eq!(end.transport_stream_id, 18);
    assert_eq!(end.producer_sequence, 1);
    let producer_length_after_output = producer_oplog.current_oplog_index().await;

    let conflicting_mapping = StreamSessionMappingRecord {
        transport_stream_id: 18,
        ..mapping
    };
    assert!(
        streams
            .activate_forwarded_mapping(
                attachment.clone(),
                conflicting_mapping,
                remote_producer.clone(),
                121,
            )
            .await
            .is_err()
    );
    assert_eq!(
        producer_oplog.current_oplog_index().await,
        producer_length_after_output
    );

    let restarted = StreamSession::new(
        consumer_producer,
        consumer_oplog.clone(),
        StreamRegistrationInvocation::Local(consumer.invocation.idempotency_key),
        [],
    )
    .with_consumer_journal(Arc::new(TestConsumerJournal(consumer_oplog)));
    restarted.recover_session_mappings().await.unwrap();
    assert_eq!(restarted.handle(17), Some(handle));

    let mut future_epoch = attachment.clone();
    future_epoch.epoch = 2;
    assert_eq!(
        StreamAttachmentConsumerProbe::status(&restarted, &future_epoch)
            .await
            .unwrap(),
        ConsumerAttachmentStatus::EpochMismatch
    );

    let mut recreated = attachment.clone();
    recreated.expected_consumer_fingerprint = AgentFingerprint(Uuid::from_u128(24));
    assert_eq!(
        StreamAttachmentConsumerProbe::status(&restarted, &recreated)
            .await
            .unwrap(),
        ConsumerAttachmentStatus::IncarnationMismatch
    );

    let second_handle = remote_producer
        .register(
            None,
            ProducerRegistrationRequest {
                coordinate: StreamRegistrationCoordinate::Root {
                    invocation_id: producer_identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: vec![StreamValuePathStep::ListElement(1)],
                },
                ..registration(
                    &producer_identity,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: producer_identity.invocation.clone(),
                        root_kind: StreamRootKind::MethodResult,
                        recursive_value_path: Vec::new(),
                    },
                    StreamSourceKind::InvocationOutput,
                )
            },
        )
        .await
        .unwrap()
        .value;
    let partial_attachment = StreamAttachmentKey {
        stream_id: second_handle.stream_id,
        epoch: 2,
        ..attachment.clone()
    };
    let partial_mapping = StreamSessionMappingRecord {
        transport_stream_id: 19,
        handle: second_handle,
        role: SessionStreamRole::Input,
    };
    restarted
        .append_record(
            None,
            StreamSessionRecord::TopologyPrepared(StreamTopologyPreparedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: restarted.session_key.clone(),
                attachment: partial_attachment.clone(),
                mapping: partial_mapping.clone(),
            }),
        )
        .await
        .unwrap();
    let consumer_length = restarted.oplog.current_oplog_index().await;
    let producer_length = producer_oplog.current_oplog_index().await;
    assert!(
        restarted
            .activate_forwarded_mapping(
                partial_attachment.clone(),
                partial_mapping.clone(),
                remote_producer.clone(),
                130,
            )
            .await
            .is_err()
    );
    assert_eq!(restarted.oplog.current_oplog_index().await, consumer_length);
    assert_eq!(producer_oplog.current_oplog_index().await, producer_length);
    assert!(restarted.handle(19).is_none());
    assert!(restarted.complete().await.is_err());
    restarted
        .append_record(
            None,
            StreamSessionRecord::TopologyActivated(StreamTopologyActivatedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: restarted.session_key.clone(),
                attachment: partial_attachment,
                mapping: partial_mapping,
            }),
        )
        .await
        .unwrap();
    assert!(restarted.complete().await.is_err());
}

#[test]
#[test_r::timeout("30s")]
async fn local_topology_cannot_activate_before_exact_session_attachment() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let remote_identity = TestIdentity {
        environment_id: EnvironmentId(Uuid::from_u128(21)),
        agent_id: AgentId::from_parts(7, 2),
        fingerprint: AgentFingerprint(Uuid::from_u128(23)),
        invocation: StreamInvocationId {
            callee_environment_id: EnvironmentId(Uuid::from_u128(21)),
            callee: AgentId::from_parts(7, 2),
            callee_fingerprint: AgentFingerprint(Uuid::from_u128(23)),
            idempotency_key: uuid::Uuid::from_u128(405).into(),
        },
    };
    let remote_producer = DurableStreamStore::load(
        Arc::new(TestOplog::default()),
        remote_identity.environment_id,
        remote_identity.agent_id,
        remote_identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = remote_producer
        .register(
            None,
            registration(
                &remote_identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: remote_identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let attachment_id = AttachmentId::primary(
        identity.environment_id,
        &identity.agent_id,
        &identity.invocation.idempotency_key,
    )
    .unwrap();
    let attempt_id = AttemptId::fresh();
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 17,
        handle: handle.clone(),
        role: SessionStreamRole::Input,
    };
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Prepared(StreamSessionPreparedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                public_session_id: identity.invocation.idempotency_key.to_string(),
                route_scope: None,
                session_key: identity.invocation.idempotency_key,
                expiry_policy: StreamSessionExpiryPolicy::None,
                expiry_deadline_millis: None,
                attempt: StartAttemptDescriptor {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: identity.invocation.clone(),
                    attachment_id,
                    expected_callee_fingerprint: identity.fingerprint,
                    attempt_id,
                    invocation: PersistedStreamInvocationDescriptor {
                        format_version: DURABLE_STREAM_FORMAT_VERSION,
                        session_key: identity.invocation.clone(),
                        target_component_revision: ComponentRevision::INITIAL,
                        target: PersistedInvocationTarget::AgentMethod {
                            method_name: "consume".to_string(),
                        },
                        invocation_value: vec![1],
                        stream_handles: vec![handle.clone()],
                        execution_config: vec![2],
                        effective_identity: vec![3],
                    },
                    effective_identity: vec![3],
                    live_join_buffer_events: 8,
                },
                stream_mappings: vec![StreamBindingRecord::foreign(&mapping)],
            }),
        )
        .await
        .unwrap();
    let attachment = StreamAttachmentKey {
        attachment_id,
        stream_id: handle.stream_id,
        epoch: 1,
        session_key: identity.invocation.clone(),
        producer_environment_id: remote_identity.environment_id,
        producer: remote_identity.agent_id,
        expected_producer_fingerprint: remote_identity.fingerprint,
        consumer_environment_id: identity.environment_id,
        consumer: identity.agent_id,
        expected_consumer_fingerprint: identity.fingerprint,
        consumer_invocation: identity.invocation.clone(),
    };
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    )
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));

    assert!(
        streams
            .activate_forwarded_mapping(
                attachment.clone(),
                mapping.clone(),
                remote_producer.clone(),
                100
            )
            .await
            .is_err()
    );
    assert_eq!(
        streams
            .topology_state(&attachment, Some(&mapping))
            .await
            .unwrap(),
        ConsumerAttachmentStatus::Prepared
    );
    assert!(streams.handle(mapping.transport_stream_id).is_none());

    let pending_invocation_oplog_index = oplog
        .add(OplogEntry::pending_agent_invocation(
            None,
            identity.invocation.idempotency_key,
            Box::new(InvocationRequestOperation::SaveSnapshot),
            OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::SaveSnapshot {
                caller: golem_common::model::caller::Caller::anonymous(),
            })),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
            Default::default(),
            true,
            None,
        ))
        .await
        .unwrap();
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Attached(StreamSessionAttachedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: identity.invocation.idempotency_key,
                acceptance: oplog.session_acceptance(&identity.invocation.idempotency_key),
                attachment_id,
                attempt_id,
                epoch: 1,
                pending_invocation_oplog_index,
            }),
        )
        .await
        .unwrap();
    streams
        .activate_forwarded_mapping(
            attachment.clone(),
            mapping.clone(),
            remote_producer.clone(),
            110,
        )
        .await
        .unwrap();
    assert_eq!(
        streams
            .topology_state(&attachment, Some(&mapping))
            .await
            .unwrap(),
        ConsumerAttachmentStatus::Active
    );
    assert_eq!(streams.handle(mapping.transport_stream_id), Some(handle));
}

#[test]
async fn oversized_remote_result_is_rejected_before_any_session_write() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let base_handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let streams = StreamSession::new(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    let stream_count = MAX_NEW_STREAM_HANDLES_PER_VALUE + 1;
    let mut mappings = Vec::with_capacity(stream_count);
    let mut elements = Vec::with_capacity(stream_count);
    for position in 0..stream_count {
        let mut handle = base_handle.clone();
        handle.stream_id = golem_common::base_model::durable_stream::StreamId(Uuid::from_u128(
            10_000 + position as u128,
        ));
        mappings.push(StreamSessionMappingRecord {
            transport_stream_id: position as u64,
            handle,
            role: SessionStreamRole::Output,
        });
        elements.push(ProtoSchemaValue {
            value: Some(schema_value::Value::StreamReference(
                SchemaValueStreamReference {
                    stream_id: position as u64,
                },
            )),
        });
    }
    let value = ProtoSchemaValue {
        value: Some(schema_value::Value::ListValue(ListValue { elements })),
    };
    let element = SchemaType::u8();
    let root = SchemaType::list(SchemaType::stream(Some(element)));
    let graph = SchemaGraph::anonymous(root.clone());
    let before = oplog.current_oplog_index().await;

    let error = streams
        .materialize_remote_result(value, mappings, &graph, &root)
        .await
        .unwrap_err();

    assert!(error.contains("ResourceExhausted"));
    assert_eq!(oplog.current_oplog_index().await, before);
}

#[test]
async fn remote_result_schema_mismatch_is_rejected_before_caller_mutation() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let wrong_element = SchemaType::string();
    let wrong_graph = SchemaGraph::anonymous(wrong_element.clone());
    let mut request = registration(
        &identity,
        StreamRegistrationCoordinate::Root {
            invocation_id: identity.invocation.clone(),
            root_kind: StreamRootKind::MethodResult,
            recursive_value_path: Vec::new(),
        },
        StreamSourceKind::InvocationOutput,
    );
    request.element_schema_fingerprint =
        schema_fingerprint_v1(&wrong_graph, Some(&wrong_element)).unwrap();
    let handle = producer.register(None, request).await.unwrap().value;
    let streams = StreamSession::new(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    let expected_root = SchemaType::stream(Some(SchemaType::u32()));
    let expected_graph = SchemaGraph::anonymous(expected_root.clone());
    let value = ProtoSchemaValue {
        value: Some(schema_value::Value::StreamReference(
            SchemaValueStreamReference { stream_id: 7 },
        )),
    };
    let before = oplog.current_oplog_index().await;

    let error = streams
        .materialize_remote_result(
            value,
            vec![StreamSessionMappingRecord {
                transport_stream_id: 7,
                handle: handle.clone(),
                role: SessionStreamRole::Output,
            }],
            &expected_graph,
            &expected_root,
        )
        .await
        .unwrap_err();

    assert!(error.contains("wrong schema fingerprint"));
    assert_eq!(oplog.current_oplog_index().await, before);
    assert!(
        streams
            .mapping_for_handle(&handle, SessionStreamRole::Output)
            .is_none()
    );
    assert!(streams.remote_result_record().await.unwrap().is_none());
}

#[test]
async fn remote_result_schema_validation_accepts_a_stream_in_union_branch_one() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let root = union_with_stream_in_second_branch();
    let graph = SchemaGraph::anonymous(root.clone());
    let element = SchemaType::u32();
    let mut request = registration(
        &identity,
        StreamRegistrationCoordinate::Root {
            invocation_id: identity.invocation.clone(),
            root_kind: StreamRootKind::MethodResult,
            recursive_value_path: vec![
                StreamValuePathStep::UnionBranch(1),
                StreamValuePathStep::RecordField(1),
            ],
        },
        StreamSourceKind::InvocationOutput,
    );
    request.element_schema_fingerprint = schema_fingerprint_v1(&graph, Some(&element)).unwrap();
    let handle = producer.register(None, request).await.unwrap().value;
    let local = StreamSessionMappingRecord {
        transport_stream_id: 3,
        handle: handle.clone(),
        role: SessionStreamRole::Output,
    };
    let local_binding = persist_local_mapping(
        &producer,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        &local,
    )
    .await;
    let streams = open_local_session(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [local],
    )
    .await
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
    let value = encode_recursive_stream_value_with_schema(
        &stream_union_value(SchemaValueStream::from_host_endpoint(())),
        &graph,
        &root,
        |_, path| {
            assert_eq!(
                path,
                [
                    StreamValuePathStep::UnionBranch(1),
                    StreamValuePathStep::RecordField(1),
                ]
            );
            Ok(11)
        },
    )
    .unwrap();

    let result = streams
        .materialize_remote_result(
            value,
            vec![StreamSessionMappingRecord {
                transport_stream_id: 11,
                handle: handle.clone(),
                role: SessionStreamRole::Output,
            }],
            &graph,
            &root,
        )
        .await
        .unwrap();

    use golem_common::model::oplog::payload::types::RecordedRpcResult;
    let recorded = streams.record_rpc_result(Ok(result.clone())).await.unwrap();
    let RecordedRpcResult::Remote(reference) = &recorded else {
        panic!("a journalled RPC result must not store another inline copy");
    };
    let expected = SchemaValue::Union(UnionValuePayload {
        tag: "stream".into(),
        body: Box::new(SchemaValue::Record {
            fields: vec![
                SchemaValue::String("stream".into()),
                SchemaValue::Tuple { elements: vec![] },
            ],
        }),
    });
    let reconstructed = StreamSession::new(
        streams.producer.clone(),
        oplog.clone(),
        streams.session_reference.clone(),
        [],
    )
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog)));
    let restored = reconstructed
        .resolve_rpc_result(recorded.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(strip_streams(restored), expected);
    assert_eq!(
        reconstructed.materialized_mappings(),
        streams.materialized_mappings()
    );
    let mut wrong = reference.clone();
    wrong.index = wrong.index.next();
    assert!(
        reconstructed
            .resolve_rpc_result(RecordedRpcResult::Remote(wrong))
            .await
            .is_err()
    );
    let mut wrong = reference.clone();
    wrong.session_key = StreamRegistrationInvocation::Local(Uuid::from_u128(0x991).into());
    assert!(
        reconstructed
            .resolve_rpc_result(RecordedRpcResult::Remote(wrong))
            .await
            .is_err()
    );
    let scalar = SchemaValue::String("not from the stream journal".into());
    assert_eq!(
        reconstructed
            .resolve_rpc_result(RecordedRpcResult::Inline(Ok(scalar.clone())))
            .await
            .unwrap()
            .unwrap(),
        scalar
    );

    let SchemaValue::Union(result) = result else {
        panic!("expected union result")
    };
    assert_eq!(result.tag, "stream");
    assert_eq!(streams.binding(3).unwrap(), local_binding);
    let foreign = streams
        .mapping_for_reference(
            &StreamRecordReference::Foreign(handle.clone()),
            SessionStreamRole::Output,
        )
        .unwrap();
    assert_ne!(foreign.transport_stream_id, 3);
    assert_eq!(
        streams
            .ensure_nested_mapping(None, handle.clone(), SessionStreamRole::Output)
            .await
            .unwrap(),
        foreign
    );
    assert_eq!(
        streams
            .mapping_for_handle(&handle, SessionStreamRole::Output)
            .unwrap()
            .role,
        SessionStreamRole::Output
    );
    streams
        .producer
        .end(
            None,
            handle.stream_id,
            0,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();
    let mut reader = streams.stream_reader(foreign.clone(), None).await.unwrap();
    let terminal = reader.next().await.unwrap().unwrap();
    assert!(matches!(
        terminal.payload,
        CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Finished)
    ));
    assert_eq!(
        streams.binding(foreign.transport_stream_id).unwrap().source,
        StreamRecordReference::Foreign(handle)
    );
}

/// A read of a committed output batch that the storage did not answer stays a transient
/// `Unreadable` through the packed-byte coalescing, so the attachment ends without a session
/// terminal, and a later pump delivers every byte exactly once after the storage answers again.
#[test]
async fn packed_output_keeps_an_unanswered_batch_read_transient_and_resumes_without_loss() {
    let identity = identity();
    let attachment_id = AttachmentId::primary(
        identity.environment_id,
        &identity.agent_id,
        &identity.invocation.idempotency_key,
    )
    .unwrap();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let session_key = identity.invocation.clone();
    let mut request = registration(
        &identity,
        StreamRegistrationCoordinate::Root {
            invocation_id: session_key.clone(),
            root_kind: StreamRootKind::MethodResult,
            recursive_value_path: Vec::new(),
        },
        StreamSourceKind::InvocationOutput,
    );
    request.session_mapping = Some(StreamSessionMapping {
        session_key: session_key.clone(),
        attachment_id,
        role: SessionStreamRole::Output,
    });
    let handle = producer.register(None, request).await.unwrap().value;
    let binding = producer
        .local_binding(5, &handle, SessionStreamRole::Output)
        .await
        .unwrap();
    // The first batch fills a whole read segment, so the second batch is read while the first
    // bytes are still being coalesced into one output item.
    let first_batch = (0..=255u8).collect::<Vec<_>>();
    let second_batch = vec![7u8, 8, 9];
    producer
        .write_items(
            None,
            handle.stream_id,
            0,
            StreamItemsPayload::PackedU8(first_batch.clone()),
        )
        .await
        .unwrap();
    let second_written = producer
        .write_items(
            None,
            handle.stream_id,
            first_batch.len() as u64,
            StreamItemsPayload::PackedU8(second_batch.clone()),
        )
        .await
        .unwrap();
    producer
        .end(
            None,
            handle.stream_id,
            (first_batch.len() + second_batch.len()) as u64,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();
    let attempt_id = AttemptId::fresh();
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Prepared(StreamSessionPreparedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                public_session_id: session_key.idempotency_key.to_string(),
                route_scope: None,
                session_key: session_key.idempotency_key,
                expiry_policy: StreamSessionExpiryPolicy::None,
                expiry_deadline_millis: None,
                attempt: StartAttemptDescriptor {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: session_key.clone(),
                    attachment_id,
                    expected_callee_fingerprint: identity.fingerprint,
                    attempt_id,
                    invocation: PersistedStreamInvocationDescriptor {
                        format_version: DURABLE_STREAM_FORMAT_VERSION,
                        session_key: session_key.clone(),
                        target_component_revision: ComponentRevision::INITIAL,
                        target: PersistedInvocationTarget::AgentMethod {
                            method_name: "produce".to_string(),
                        },
                        invocation_value: vec![1],
                        stream_handles: Vec::new(),
                        execution_config: vec![2],
                        effective_identity: vec![3],
                    },
                    effective_identity: vec![3],
                    live_join_buffer_events: 8,
                },
                stream_mappings: Vec::new(),
            }),
        )
        .await
        .unwrap();
    let pending_invocation_oplog_index = oplog
        .add(OplogEntry::pending_agent_invocation(
            None,
            session_key.idempotency_key,
            Box::new(InvocationRequestOperation::SaveSnapshot),
            OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::SaveSnapshot {
                caller: golem_common::model::caller::Caller::anonymous(),
            })),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
            Default::default(),
            true,
            None,
        ))
        .await
        .unwrap();
    StreamSession::open(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Remote(session_key.clone()),
        [binding.clone()],
    )
    .await
    .unwrap()
    .append_record(
        None,
        StreamSessionRecord::Attached(StreamSessionAttachedRecord {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            session_key: session_key.idempotency_key,
            acceptance: oplog.session_acceptance(&session_key.idempotency_key),
            attachment_id,
            attempt_id,
            epoch: 1,
            pending_invocation_oplog_index,
        }),
    )
    .await
    .unwrap();

    // A reloaded producer holds no committed batch in memory, so the output reads the oplog.
    let reloaded = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::open(
        reloaded,
        oplog.clone(),
        StreamRegistrationInvocation::Remote(session_key),
        [binding],
    )
    .await
    .unwrap()
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())))
    .with_attachment(1, attempt_id);
    oplog.make_reads_unavailable([second_written.value[0].producer_oplog_index()]);

    let (responses, mut receiver) = InvocationSessionSender::channel(8);
    let error = streams
        .pump_output_streams_from(&HashMap::new(), &[5], &[5], &responses)
        .await
        .unwrap_err();
    drop(responses);
    assert!(
        matches!(&error, SessionError::Unreadable(unreadable) if unreadable.is_transient()),
        "the unanswered read must keep its kind, got {error:?}"
    );
    assert!(
        receiver.recv().await.is_none(),
        "no partial item reaches the client"
    );
    assert_eq!(streams.persisted_finished().await.unwrap(), None);

    oplog.make_reads_unavailable([]);
    let (responses, mut receiver) = InvocationSessionSender::channel(8);
    streams
        .pump_output_streams_from(&HashMap::new(), &[5], &[5], &responses)
        .await
        .unwrap();
    drop(responses);
    let mut delivered = Vec::new();
    let mut ends = 0;
    while let Some(response) = receiver.recv().await {
        match response.unwrap().response {
            Some(invocation_response::Response::OutputItem(item)) => {
                assert_eq!(item.transport_stream_id, 5);
                assert_eq!(item.producer_sequence, delivered.len() as u64);
                delivered.extend(item.packed_u8);
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                assert_finished_output_end(&end);
                assert_eq!(end.transport_stream_id, 5);
                ends += 1;
            }
            other => panic!("unexpected resumed output response: {other:?}"),
        }
    }
    assert_eq!(delivered, [first_batch, second_batch].concat());
    assert_eq!(ends, 1);
}

#[test]
async fn output_catch_up_persists_a_missing_nested_transport_mapping_before_emitting() {
    let identity = identity();
    let attachment_id = AttachmentId::primary(
        identity.environment_id,
        &identity.agent_id,
        &identity.invocation.idempotency_key,
    )
    .unwrap();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let session_key = identity.invocation.clone();
    let mut root_request = registration(
        &identity,
        StreamRegistrationCoordinate::Root {
            invocation_id: session_key.clone(),
            root_kind: StreamRootKind::MethodResult,
            recursive_value_path: Vec::new(),
        },
        StreamSourceKind::InvocationOutput,
    );
    root_request.session_mapping = Some(StreamSessionMapping {
        session_key: session_key.clone(),
        attachment_id,
        role: SessionStreamRole::Output,
    });
    let root = producer.register(None, root_request).await.unwrap().value;
    let root_binding = producer
        .local_binding(7, &root, SessionStreamRole::Output)
        .await
        .unwrap();
    let nested_request = registration(
        &identity,
        StreamRegistrationCoordinate::Nested {
            parent_stream_id: root.stream_id,
            parent_producer_sequence: 0,
            recursive_value_path: Vec::new(),
        },
        StreamSourceKind::Nested,
    );
    let canonical_value = ProtoSchemaValue {
        value: Some(schema_value::Value::StreamReference(
            SchemaValueStreamReference { stream_id: 0 },
        )),
    };
    let root_written = producer
        .write_items_with_nested(
            None,
            root.stream_id,
            0,
            StreamItemsPayload::Values(vec![canonical_value.encode_to_vec()]),
            vec![nested_request],
        )
        .await
        .unwrap();
    let root_ended = producer
        .end(
            None,
            root.stream_id,
            1,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();
    let nested = producer.nested_handles(root.stream_id, 0).await.unwrap()[0].clone();
    let nested_written = producer
        .write_items(
            None,
            nested.stream_id,
            0,
            StreamItemsPayload::PackedU8(vec![10, 11]),
        )
        .await
        .unwrap();
    producer
        .end(
            None,
            nested.stream_id,
            2,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();
    let attempt_id = AttemptId::fresh();
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Prepared(StreamSessionPreparedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                public_session_id: session_key.idempotency_key.to_string(),
                route_scope: None,
                session_key: session_key.idempotency_key,
                expiry_policy: StreamSessionExpiryPolicy::None,
                expiry_deadline_millis: None,
                attempt: StartAttemptDescriptor {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: session_key.clone(),
                    attachment_id,
                    expected_callee_fingerprint: identity.fingerprint,
                    attempt_id,
                    invocation: PersistedStreamInvocationDescriptor {
                        format_version: DURABLE_STREAM_FORMAT_VERSION,
                        session_key: session_key.clone(),
                        target_component_revision: ComponentRevision::INITIAL,
                        target: PersistedInvocationTarget::AgentMethod {
                            method_name: "produce".to_string(),
                        },
                        invocation_value: vec![1],
                        stream_handles: Vec::new(),
                        execution_config: vec![2],
                        effective_identity: vec![3],
                    },
                    effective_identity: vec![3],
                    live_join_buffer_events: 8,
                },
                stream_mappings: Vec::new(),
            }),
        )
        .await
        .unwrap();
    let pending_invocation_oplog_index = oplog
        .add(OplogEntry::pending_agent_invocation(
            None,
            session_key.idempotency_key,
            Box::new(InvocationRequestOperation::SaveSnapshot),
            OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::SaveSnapshot {
                caller: golem_common::model::caller::Caller::anonymous(),
            })),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
            Default::default(),
            true,
            None,
        ))
        .await
        .unwrap();
    let streams = StreamSession::open(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Remote(session_key.clone()),
        [root_binding.clone()],
    )
    .await
    .unwrap()
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
    streams
        .append_record(
            None,
            StreamSessionRecord::Attached(
                golem_common::base_model::durable_stream::StreamSessionAttachedRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: session_key.idempotency_key,
                    acceptance: oplog.session_acceptance(&session_key.idempotency_key),
                    attachment_id,
                    attempt_id,
                    epoch: 1,
                    pending_invocation_oplog_index,
                },
            ),
        )
        .await
        .unwrap();
    let streams = streams.with_attachment(1, attempt_id);
    assert!(
        streams
            .mapping_for_handle(&nested, SessionStreamRole::Output)
            .is_none()
    );
    let (responses, mut receiver) = InvocationSessionSender::channel(4);
    let discovered = streams
        .pump_output_stream_from(7, root.clone(), None, &responses)
        .await
        .unwrap();
    let [discovered_mapping] = discovered.as_slice() else {
        panic!("catch-up must discover exactly one nested output stream")
    };
    assert_eq!(discovered_mapping.handle, nested);
    assert!(matches!(
        streams
            .binding(discovered_mapping.transport_stream_id)
            .unwrap()
            .source,
        StreamRecordReference::Local(_)
    ));
    let item = receiver.recv().await.unwrap().unwrap();
    let Some(invocation_response::Response::OutputItem(item)) = item.response else {
        panic!("catch-up must emit the enclosing output item first")
    };
    assert_eq!(item.new_stream_mappings.len(), 1);
    assert_eq!(
        item.new_stream_mappings[0].transport_stream_id,
        discovered_mapping.transport_stream_id
    );
    let nested_transport_stream_id = discovered_mapping.transport_stream_id;

    let (packed_responses, mut packed_receiver) = InvocationSessionSender::channel(2);
    streams
        .pump_output_stream_from(
            nested_transport_stream_id,
            nested.clone(),
            None,
            &packed_responses,
        )
        .await
        .unwrap();
    let Some(invocation_response::Response::OutputItem(packed)) =
        packed_receiver.recv().await.unwrap().unwrap().response
    else {
        panic!("packed durable bytes must produce an output item")
    };
    assert_eq!(packed.producer_sequence, 0);
    assert_eq!(packed.logical_item_count, 2);
    assert_eq!(packed.packed_u8, vec![10, 11]);
    assert!(packed.value.is_none());
    assert!(packed.new_stream_mappings.is_empty());
    assert_eq!(
        packed.durable_offset,
        nested_written.value[1].as_bytes().to_vec()
    );
    let Some(invocation_response::Response::StreamEnd(end)) =
        packed_receiver.recv().await.unwrap().unwrap().response
    else {
        panic!("packed durable bytes must preserve their terminal")
    };
    assert_finished_output_end(&end);
    assert_eq!(end.producer_sequence, 2);

    let mut lone_request = registration(
        &identity,
        StreamRegistrationCoordinate::Root {
            invocation_id: session_key.clone(),
            root_kind: StreamRootKind::MethodResult,
            recursive_value_path: vec![StreamValuePathStep::RecordField(1)],
        },
        StreamSourceKind::InvocationOutput,
    );
    lone_request.session_mapping = Some(StreamSessionMapping {
        session_key: session_key.clone(),
        attachment_id,
        role: SessionStreamRole::Output,
    });
    let lone = producer.register(None, lone_request).await.unwrap().value;
    let lone_transport_stream_id = streams.allocate_transport_stream_id().unwrap();
    streams
        .insert_binding_mapping(
            producer
                .local_binding(lone_transport_stream_id, &lone, SessionStreamRole::Output)
                .await
                .unwrap(),
            StreamSessionMappingRecord {
                transport_stream_id: lone_transport_stream_id,
                handle: lone.clone(),
                role: SessionStreamRole::Output,
            },
        )
        .unwrap();
    let (lone_responses, mut lone_receiver) = InvocationSessionSender::channel(2);
    let lone_streams = streams.clone();
    let lone_for_pump = lone.clone();
    let lone_pump = tokio::spawn(async move {
        lone_streams
            .pump_output_stream_from(
                lone_transport_stream_id,
                lone_for_pump,
                None,
                &lone_responses,
            )
            .await
    });
    let lone_written = producer
        .write_items(
            None,
            lone.stream_id,
            0,
            StreamItemsPayload::PackedU8(vec![99]),
        )
        .await
        .unwrap();
    let lone_item = tokio::time::timeout(
        PACKED_U8_OUTPUT_FLUSH_DELAY + Duration::from_millis(100),
        lone_receiver.recv(),
    )
    .await
    .expect("a lone packed byte exceeded the bounded output flush delay")
    .unwrap()
    .unwrap();
    let Some(invocation_response::Response::OutputItem(lone_item)) = lone_item.response else {
        panic!("a lone packed byte must produce an output item")
    };
    assert_eq!(lone_item.packed_u8, vec![99]);
    assert_eq!(lone_item.logical_item_count, 1);
    assert_eq!(
        lone_item.durable_offset,
        lone_written.value[0].as_bytes().to_vec()
    );
    producer
        .end(
            None,
            lone.stream_id,
            1,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();
    let Some(invocation_response::Response::StreamEnd(end)) =
        lone_receiver.recv().await.unwrap().unwrap().response
    else {
        panic!("a lone packed byte must preserve its terminal")
    };
    assert_finished_output_end(&end);
    lone_pump.await.unwrap().unwrap();

    let restarted = StreamSession::open(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Remote(session_key),
        [root_binding],
    )
    .await
    .unwrap()
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog)))
    .with_attachment(1, attempt_id);
    restarted.recover_session_mappings().await.unwrap();
    assert!(matches!(
        restarted
            .binding(nested_transport_stream_id)
            .unwrap()
            .source,
        StreamRecordReference::Local(_)
    ));
    assert_eq!(
        restarted
            .mapping_for_handle(&nested, SessionStreamRole::Output)
            .unwrap()
            .transport_stream_id,
        nested_transport_stream_id
    );
    let cursors = HashMap::from([
        (root.stream_id, Some(root_written.value[0])),
        (nested.stream_id, Some(nested_written.value[0])),
    ]);
    let (responses, mut receiver) = InvocationSessionSender::channel(8);
    restarted
        .pump_output_streams_from(&cursors, &[7], &[7, nested_transport_stream_id], &responses)
        .await
        .unwrap();
    drop(responses);
    let mut replayed_nested_offsets = Vec::new();
    let mut ended_streams = HashSet::new();
    while let Some(response) = receiver.recv().await {
        match response.unwrap().response {
            Some(invocation_response::Response::OutputItem(item)) => {
                assert_eq!(item.transport_stream_id, nested_transport_stream_id);
                replayed_nested_offsets.push(item.durable_offset);
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                assert_finished_output_end(&end);
                ended_streams.insert(end.transport_stream_id);
            }
            other => panic!("unexpected resumed nested output response: {other:?}"),
        }
    }
    assert_eq!(
        replayed_nested_offsets,
        vec![nested_written.value[1].as_bytes().to_vec()]
    );
    assert_eq!(
        ended_streams,
        HashSet::from([7, nested_transport_stream_id])
    );

    let terminal_parent_cursors = HashMap::from([
        (root.stream_id, Some(root_ended.value)),
        (nested.stream_id, Some(nested_written.value[0])),
    ]);
    let (responses, mut receiver) = InvocationSessionSender::channel(8);
    tokio::time::timeout(
        Duration::from_secs(1),
        restarted.pump_output_streams_from(
            &terminal_parent_cursors,
            &[7],
            &[7, nested_transport_stream_id],
            &responses,
        ),
    )
    .await
    .expect("resume from a parent terminal cursor must complete")
    .unwrap();
    drop(responses);
    let mut replayed_nested = Vec::new();
    let mut ended_streams = HashSet::new();
    while let Some(response) = receiver.recv().await {
        match response.unwrap().response {
            Some(invocation_response::Response::OutputItem(item)) => {
                replayed_nested.push((item.transport_stream_id, item.packed_u8));
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                assert_finished_output_end(&end);
                ended_streams.insert(end.transport_stream_id);
            }
            other => panic!("unexpected terminal-parent resume response: {other:?}"),
        }
    }
    assert_eq!(
        replayed_nested,
        vec![(nested_transport_stream_id, vec![11])]
    );
    assert_eq!(ended_streams, HashSet::from([nested_transport_stream_id]));

    // Early and result-time traversal may both reach a root or an already announced child.
    let (responses, mut receiver) = InvocationSessionSender::channel(8);
    let seen = Default::default();
    let roots = [7];
    let known = [7, nested_transport_stream_id];
    let (early, result) = tokio::join!(
        restarted.pump_output_streams_once(&cursors, &roots, &[], &seen, &responses),
        restarted.pump_output_streams_once(&cursors, &roots, &known, &seen, &responses),
    );
    early.unwrap();
    result.unwrap();
    drop(responses);
    let mut terminals = HashSet::new();
    let mut bytes = Vec::new();
    while let Some(response) = receiver.recv().await {
        match response.unwrap().response {
            Some(invocation_response::Response::OutputItem(item)) => {
                assert_eq!(item.transport_stream_id, nested_transport_stream_id);
                bytes.extend(item.packed_u8);
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                assert_finished_output_end(&end);
                assert!(
                    terminals.insert(end.transport_stream_id),
                    "duplicate terminal"
                );
            }
            other => panic!("unexpected shared pump response: {other:?}"),
        }
    }
    assert_eq!(bytes, vec![11]);
    assert_eq!(terminals, HashSet::from([7, nested_transport_stream_id]));

    let received_root = restarted
        .ensure_nested_mapping(None, root.clone(), SessionStreamRole::Output)
        .await
        .unwrap();
    let (responses, _receiver) = InvocationSessionSender::channel(4);
    let received_children = restarted
        .pump_output_stream_from(
            received_root.transport_stream_id,
            root.clone(),
            None,
            &responses,
        )
        .await
        .unwrap();
    assert_eq!(received_children.len(), 1);
    let received_child = &received_children[0];
    assert_ne!(
        received_child.transport_stream_id,
        nested_transport_stream_id
    );
    let binding = restarted
        .binding(received_child.transport_stream_id)
        .unwrap();
    assert_eq!(
        binding.source,
        StreamRecordReference::Foreign(nested.clone())
    );
    let replayed = restarted
        .output_mappings_introduced_through(
            received_root.transport_stream_id,
            &root,
            root_ended.value,
        )
        .await
        .unwrap();
    assert_eq!(replayed.mappings, received_children);
    assert!(replayed.terminal_cursor);

    let child_owner = crate::test_agent_id("forked-stream-owner");
    let child_producer = DurableStreamStore::load(
        Arc::new(TestOplog::default()),
        identity.environment_id,
        child_owner,
        AgentFingerprint(Uuid::new_v4()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        child_producer
            .materialize_bindings(&[binding])
            .await
            .unwrap()[0]
            .handle,
        nested
    );
}

#[test]
async fn resumed_foreign_parent_and_nested_output_cursors_use_the_accepted_epoch() {
    let consumer = identity();
    let producer_identity = TestIdentity {
        environment_id: EnvironmentId(Uuid::from_u128(71)),
        agent_id: AgentId::from_parts(7, 3),
        fingerprint: AgentFingerprint(Uuid::from_u128(73)),
        invocation: StreamInvocationId {
            callee_environment_id: EnvironmentId(Uuid::from_u128(71)),
            callee: AgentId::from_parts(7, 3),
            callee_fingerprint: AgentFingerprint(Uuid::from_u128(73)),
            idempotency_key: uuid::Uuid::from_u128(406).into(),
        },
    };
    let producer_oplog = Arc::new(TestOplog::default());
    let remote_producer = DurableStreamStore::load(
        producer_oplog,
        producer_identity.environment_id,
        producer_identity.agent_id,
        producer_identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let root = remote_producer
        .register(
            None,
            registration(
                &producer_identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: producer_identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let root_written = remote_producer
        .write_items_with_nested(
            None,
            root.stream_id,
            0,
            StreamItemsPayload::Values(vec![
                ProtoSchemaValue {
                    value: Some(schema_value::Value::StreamReference(
                        SchemaValueStreamReference { stream_id: 0 },
                    )),
                }
                .encode_to_vec(),
            ]),
            vec![registration(
                &producer_identity,
                StreamRegistrationCoordinate::Nested {
                    parent_stream_id: root.stream_id,
                    parent_producer_sequence: 0,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::Nested,
            )],
        )
        .await
        .unwrap();
    remote_producer
        .end(
            None,
            root.stream_id,
            1,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();
    let nested = remote_producer
        .nested_handles(root.stream_id, 0)
        .await
        .unwrap()[0]
        .clone();
    let nested_written = remote_producer
        .write_items(
            None,
            nested.stream_id,
            0,
            StreamItemsPayload::PackedU8(vec![10, 11]),
        )
        .await
        .unwrap();
    remote_producer
        .end(
            None,
            nested.stream_id,
            2,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();

    let consumer_oplog = Arc::new(TestOplog::default());
    let consumer_producer = DurableStreamStore::load(
        consumer_oplog.clone(),
        consumer.environment_id,
        consumer.agent_id,
        consumer.fingerprint,
        None,
    )
    .await
    .unwrap();
    let attachment_id = AttachmentId::primary(
        consumer.environment_id,
        &consumer.agent_id,
        &consumer.invocation.idempotency_key,
    )
    .unwrap();
    let start_attempt_id = AttemptId::fresh();
    let streams = StreamSession::new(
        consumer_producer,
        consumer_oplog.clone(),
        StreamRegistrationInvocation::Local(consumer.invocation.idempotency_key),
        [],
    )
    .with_consumer_journal(Arc::new(TestConsumerJournal(consumer_oplog.clone())))
    .with_rpc(Arc::new(AttachedProducerRpc {
        producer: remote_producer.clone(),
        cancellation_owner: None,
        stall_next_cancel: Default::default(),
        scripted_reads: Mutex::default(),
        pending_read: Mutex::default(),
        read_requests: Mutex::default(),
    }))
    .with_auth_ctx(Arc::new(AuthCtx::System));
    streams
        .append_record(
            None,
            StreamSessionRecord::Prepared(StreamSessionPreparedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                public_session_id: consumer.invocation.idempotency_key.to_string(),
                route_scope: None,
                session_key: consumer.invocation.idempotency_key,
                expiry_policy: StreamSessionExpiryPolicy::None,
                expiry_deadline_millis: None,
                attempt: StartAttemptDescriptor {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: consumer.invocation.clone(),
                    attachment_id,
                    expected_callee_fingerprint: consumer.fingerprint,
                    attempt_id: start_attempt_id,
                    invocation: PersistedStreamInvocationDescriptor {
                        format_version: DURABLE_STREAM_FORMAT_VERSION,
                        session_key: consumer.invocation.clone(),
                        target_component_revision: ComponentRevision::INITIAL,
                        target: PersistedInvocationTarget::AgentMethod {
                            method_name: "resume-foreign".to_string(),
                        },
                        invocation_value: vec![1],
                        stream_handles: Vec::new(),
                        execution_config: vec![2],
                        effective_identity: vec![3],
                    },
                    effective_identity: vec![3],
                    live_join_buffer_events: 8,
                },
                stream_mappings: Vec::new(),
            }),
        )
        .await
        .unwrap();
    let pending_invocation_oplog_index = consumer_oplog
        .add(OplogEntry::pending_agent_invocation(
            None,
            consumer.invocation.idempotency_key,
            Box::new(InvocationRequestOperation::SaveSnapshot),
            OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::SaveSnapshot {
                caller: golem_common::model::caller::Caller::anonymous(),
            })),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
            Default::default(),
            true,
            None,
        ))
        .await
        .unwrap();
    streams
        .append_record(
            None,
            StreamSessionRecord::Attached(StreamSessionAttachedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: consumer.invocation.idempotency_key,
                acceptance: consumer_oplog.session_acceptance(&consumer.invocation.idempotency_key),
                attachment_id,
                attempt_id: start_attempt_id,
                epoch: 1,
                pending_invocation_oplog_index,
            }),
        )
        .await
        .unwrap();
    let epoch1 = streams.with_attachment(1, start_attempt_id);
    let root_mapping = StreamSessionMappingRecord {
        transport_stream_id: 17,
        handle: root.clone(),
        role: SessionStreamRole::Output,
    };
    let nested_mapping = StreamSessionMappingRecord {
        transport_stream_id: 18,
        handle: nested.clone(),
        role: SessionStreamRole::Output,
    };
    for mapping in [&root_mapping, &nested_mapping] {
        let attachment = epoch1.attachment_key(&mapping.handle, 1).unwrap();
        epoch1
            .activate_forwarded_mapping(attachment, mapping.clone(), remote_producer.clone(), 100)
            .await
            .unwrap();
    }
    let resumed_attempt_id = AttemptId::fresh();
    epoch1
        .commit_resume_attempt(StreamSessionResumeAttemptRecord {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            session_key: consumer.invocation.idempotency_key,
            attempt: ResumeAttemptDescriptor {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                operation: StreamResumeOperation::Takeover,
                session_key: consumer.invocation.clone(),
                attachment_id,
                expected_callee_fingerprint: consumer.fingerprint,
                attempt_id: resumed_attempt_id,
                expected_epoch: 1,
                effective_identity: vec![3],
                cursors: Vec::new(),
                live_join_buffer_events: 8,
            },
            accepted_epoch: 2,
        })
        .await
        .unwrap();
    let resumed = epoch1.with_attachment(2, resumed_attempt_id);
    for mapping in [&root_mapping, &nested_mapping] {
        let attachment = resumed.attachment_key(&mapping.handle, 2).unwrap();
        resumed
            .activate_forwarded_mapping(attachment, mapping.clone(), remote_producer.clone(), 200)
            .await
            .unwrap();
    }

    let drain = StreamSession::new(
        resumed.producer.clone(),
        consumer_oplog.clone(),
        StreamRegistrationInvocation::Local(consumer.invocation.idempotency_key),
        [],
    );
    let stale_transport = drain.clone().with_attachment(1, start_attempt_id);
    drain.recover_session_mappings().await.unwrap();
    assert_eq!(drain.mapping(17), Some(root_mapping.clone()));
    assert_eq!(drain.mapping(18), Some(nested_mapping.clone()));
    for mapping in [&root_mapping, &nested_mapping] {
        assert!(
            stale_transport
                .validate_recovered_mapping(mapping)
                .await
                .is_err()
        );
        drain.validate_recovered_mapping(mapping).await.unwrap();
    }

    let cursors = HashMap::from([
        (root.stream_id, Some(root_written.value[0])),
        (nested.stream_id, Some(nested_written.value[0])),
    ]);
    let (responses, mut receiver) = InvocationSessionSender::channel(8);
    resumed
        .pump_output_streams_from(
            &cursors,
            &[root_mapping.transport_stream_id],
            &[
                root_mapping.transport_stream_id,
                nested_mapping.transport_stream_id,
            ],
            &responses,
        )
        .await
        .unwrap();
    drop(responses);
    let mut replayed_items = Vec::new();
    let mut ended_streams = HashSet::new();
    while let Some(response) = receiver.recv().await {
        match response.unwrap().response {
            Some(invocation_response::Response::OutputItem(item)) => {
                replayed_items.push((item.transport_stream_id, item.packed_u8));
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                assert_finished_output_end(&end);
                ended_streams.insert(end.transport_stream_id);
            }
            other => panic!("unexpected resumed foreign output response: {other:?}"),
        }
    }
    assert_eq!(
        replayed_items,
        vec![(nested_mapping.transport_stream_id, vec![11])]
    );
    assert_eq!(
        ended_streams,
        HashSet::from([
            root_mapping.transport_stream_id,
            nested_mapping.transport_stream_id,
        ])
    );
}

#[test]
fn session_control_metadata_keeps_cancellation_scoped_to_its_session() {
    use golem_common::model::durable_stream::{
        StreamSessionCancelRequestedRecord, StreamSlotTombstonedRecord,
    };

    let identity = identity();
    let key = identity.invocation.clone();
    let mut other = key.clone();
    other.idempotency_key = uuid::Uuid::from_u128(407).into();
    let mut metadata = SessionControlMetadata::default();
    let owner = golem_common::model::OwnedAgentId::new(key.callee_environment_id, &key.callee);
    metadata.set_finished_for_test(OplogIndex::INITIAL);
    assert!(!metadata.needs_recovery(&owner, &key));
    for (position, session_key) in [other, key.clone()].into_iter().enumerate() {
        metadata.apply(
            OplogIndex::from_u64(1 + position as u64 * 2),
            &key,
            &StreamSessionRecord::CancelRequested(StreamSessionCancelRequestedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: StreamRegistrationInvocation::Local(session_key.idempotency_key),
            }),
            identity.environment_id,
            &identity.agent_id,
            identity.fingerprint,
        );
        metadata.apply(
            OplogIndex::from_u64(2 + position as u64 * 2),
            &key,
            &StreamSessionRecord::Tombstoned(StreamSlotTombstonedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: StreamRegistrationInvocation::Local(session_key.idempotency_key),
                slot: "$result".into(),
                role: SessionStreamRole::Output,
            }),
            identity.environment_id,
            &identity.agent_id,
            identity.fingerprint,
        );
        assert_eq!(metadata.cancellation_requested(), position == 1);
        assert_eq!(metadata.is_slot_tombstoned("$result"), position == 1);
        assert!(!metadata.needs_recovery(&owner, &key));
    }
    let encoded = golem_common::serialization::serialize(&metadata).unwrap();
    let restored: SessionControlMetadata =
        golem_common::serialization::deserialize(&encoded).unwrap();
    assert!(restored.cancellation_requested());
    assert_eq!(
        restored.tombstoned_slots(),
        &HashMap::from([("$result".into(), SessionStreamRole::Output)])
    );
    assert_eq!(restored.covered_through(), OplogIndex::from_u64(4));
}

#[test]
fn cancellation_applied_receipt_clears_only_the_exact_intent() {
    let identity = identity();
    let key = identity.invocation.clone();
    let owner = golem_common::model::OwnedAgentId::new(key.callee_environment_id, &key.callee);
    let intent = StreamConsumerCancelIntentRecord {
        format_version: DURABLE_STREAM_FORMAT_VERSION,
        session_key: StreamRegistrationInvocation::Local(key.idempotency_key),
        consumer_invocation: key.idempotency_key,
        source: StreamRecordReference::Local(LocalStreamId(OplogIndex::INITIAL)),
        epoch: 3,
        cancellation: consumer_cancellation(SessionStreamRole::Output, None),
    };
    let mut metadata = SessionControlMetadata::default();
    metadata.set_finished_for_test(OplogIndex::INITIAL);
    metadata.apply(
        OplogIndex::from_u64(1),
        &key,
        &StreamSessionRecord::ConsumerCancelIntent(intent.clone()),
        identity.environment_id,
        &identity.agent_id,
        identity.fingerprint,
    );
    assert!(metadata.needs_recovery(&owner, &key));

    let mut stale = intent.clone();
    stale.epoch += 1;
    metadata.apply(
        OplogIndex::from_u64(2),
        &key,
        &StreamSessionRecord::ConsumerCancelApplied(StreamConsumerCancelAppliedRecord {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            intent: stale,
        }),
        identity.environment_id,
        &identity.agent_id,
        identity.fingerprint,
    );
    assert!(metadata.needs_recovery(&owner, &key));
    metadata.apply(
        OplogIndex::from_u64(3),
        &key,
        &StreamSessionRecord::ConsumerCancelApplied(StreamConsumerCancelAppliedRecord {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            intent,
        }),
        identity.environment_id,
        &identity.agent_id,
        identity.fingerprint,
    );
    assert!(!metadata.needs_recovery(&owner, &key));
    let encoded = golem_common::serialization::serialize(&metadata).unwrap();
    let restored: SessionControlMetadata =
        golem_common::serialization::deserialize(&encoded).unwrap();
    assert!(!restored.needs_recovery(&owner, &key));
    assert_eq!(restored.cancellation_intent_count(), 1);
    assert_eq!(restored.applied_cancellation_count(), 1);
}

#[test]
async fn session_control_metadata_pages_history_and_reads_only_raw_suffix_after_warmup() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    for _ in 0..2050 {
        oplog
            .add(OplogEntry::interrupted())
            .await
            .expect("oplog write");
    }
    assert!(
        streams
            .session_root_output_mapping_ids()
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        oplog.take_read_ranges(),
        vec![
            (OplogIndex::INITIAL, 1024),
            (OplogIndex::from_u64(1025), 1024),
            (OplogIndex::from_u64(2049), 2),
        ]
    );
    assert!(streams.persisted_finished().await.unwrap().is_none());
    assert!(streams.remote_result_record().await.unwrap().is_none());
    assert!(oplog.take_read_ranges().is_empty());

    let attempt_id = AttemptId::fresh();
    let index = oplog
        .add(OplogEntry::StreamSession {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            record: OplogPayload::Inline(Box::new(StreamSessionRecord::CallerAttempt(
                StreamCallerAttemptRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: StreamRegistrationInvocation::Local(
                        identity.invocation.idempotency_key,
                    ),
                    attempt_id,
                },
            ))),
            summary: None,
            tool_contract: None,
        })
        .await
        .unwrap();
    // No commit: another local append must already be visible.
    assert_eq!(streams.caller_attempt_id().await.unwrap(), attempt_id);
    assert_eq!(oplog.take_read_ranges(), vec![(index, 1)]);
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(
        streams.clone().caller_attempt_id().await.unwrap(),
        attempt_id
    );
    assert!(oplog.take_read_ranges().is_empty());
}

#[test]
async fn session_mapping_recovery_pages_once_and_shares_coverage_with_clones() {
    for fenced in [false, true] {
        let identity = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let streams = StreamSession::new(
            producer.clone(),
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [],
        );
        for _ in 0..2050 {
            oplog
                .add(OplogEntry::interrupted())
                .await
                .expect("oplog write");
        }
        streams.recover_session_mappings().await.unwrap();
        assert_eq!(
            oplog.take_read_ranges().iter().map(|(_, n)| n).sum::<u64>(),
            2050
        );
        let handle = producer
            .register(
                None,
                registration(
                    &identity,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: identity.invocation.clone(),
                        root_kind: StreamRootKind::MethodResult,
                        recursive_value_path: Vec::new(),
                    },
                    StreamSourceKind::InvocationOutput,
                ),
            )
            .await
            .unwrap()
            .value;
        let binding = producer
            .local_binding(7, &handle, SessionStreamRole::Output)
            .await
            .unwrap();
        streams.recover_session_mappings().await.unwrap();
        oplog.take_read_ranges();
        if fenced {
            producer.poison_refused(&test_fence());
        } else {
            producer.poison();
        }
        streams.clone().recover_session_mappings().await.unwrap();
        assert!(oplog.take_read_ranges().is_empty());
        let next = oplog
            .add(OplogEntry::interrupted())
            .await
            .expect("oplog write");
        streams.recover_session_mappings().await.unwrap();
        assert_eq!(oplog.take_read_ranges(), vec![(next, 1)]);
        streams.clone().recover_session_mappings().await.unwrap();
        assert!(oplog.take_read_ranges().is_empty());
        oplog
            .add(OplogEntry::StreamSession {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                record: OplogPayload::Inline(Box::new(StreamSessionRecord::Mapping(
                    StreamSessionMappingUpdateRecord {
                        format_version: DURABLE_STREAM_FORMAT_VERSION,
                        session_key: StreamRegistrationInvocation::Local(
                            identity.invocation.idempotency_key,
                        ),
                        mapping: binding,
                    },
                ))),
                summary: None,
                tool_contract: None,
            })
            .await
            .unwrap();
        let error = streams.recover_session_mappings().await.unwrap_err();
        if fenced {
            assert!(matches!(error, SessionError::Fenced(_)), "{error:?}");
        } else {
            assert_eq!(error, SessionError::RecoveryRequired);
        }
        assert!(streams.mapping(7).is_none());
    }
}

#[test]
async fn suspended_control_metadata_reader_does_not_reserve_the_shared_permit() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer,
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );

    let guard = streams.control_metadata.lock().await;
    let mut suspended = Box::pin(streams.current_control_metadata());
    assert!(futures::poll!(&mut suspended).is_pending());
    drop(guard);

    let metadata = tokio::time::timeout(Duration::from_secs(1), streams.current_control_metadata())
        .await
        .expect("a suspended reader must not block an independently polled lookup")
        .unwrap();
    drop(metadata);
    drop(suspended);
}

#[test]
async fn invocation_winner_drops_queued_persisted_result_waiter_before_followup() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer,
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );

    let guard = streams.control_metadata.lock().await;
    let mut invocation = Box::pin(streams.recover_nested_input_mappings());
    assert!(futures::poll!(&mut invocation).is_pending());
    let mut result = Box::pin(streams.wait_persisted_result());
    assert!(futures::poll!(&mut result).is_pending());
    drop(guard);

    enum Winner {
        Invocation,
        Result,
    }
    let winner = tokio::select! {
        biased;
        _ = &mut result => Winner::Result,
        recovered = &mut invocation => {
            recovered.unwrap();
            Winner::Invocation
        },
    };
    assert!(matches!(winner, Winner::Invocation));

    drop(result);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), streams.persisted_result())
            .await
            .expect("the invocation follow-up must not remain behind the abandoned waiter")
            .unwrap(),
        None
    );
}

#[test]
async fn finalization_after_retirement_requires_matching_committed_finished() {
    struct FinishedJournal {
        index: Option<OplogIndex>,
        hide_first: bool,
        reads: AtomicU64,
    }

    #[async_trait::async_trait]
    #[golem_async_trait::region_simple]
    impl DurableStreamConsumerJournal for FinishedJournal {
        async fn commit(&self) -> Result<(), SessionError> {
            panic!("a repeated finalization must not commit buffered entries")
        }

        async fn committed_finished_index(
            &self,
            _session: &StreamSessionKey,
        ) -> Result<Option<OplogIndex>, SessionError> {
            let first = self.reads.fetch_add(1, Ordering::Relaxed) == 0;
            Ok(if first && self.hide_first {
                None
            } else {
                self.index
            })
        }
    }

    for (committed, hide_first, same_fingerprint, fenced) in [
        (true, false, true, false),
        (true, true, true, false),
        (false, false, true, false),
        (true, false, false, false),
        (true, true, true, true),
    ] {
        let identity = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let mut finished_key = identity.invocation.clone();
        if !same_fingerprint {
            finished_key.callee_fingerprint = AgentFingerprint::default();
            assert_ne!(finished_key, identity.invocation);
        }
        let index = oplog
            .add(OplogEntry::StreamSession {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                record: OplogPayload::Inline(Box::new(StreamSessionRecord::Finished(
                    StreamSessionFinishedRecord {
                        format_version: DURABLE_STREAM_FORMAT_VERSION,
                        session_key: if same_fingerprint {
                            StreamRegistrationInvocation::Local(finished_key.idempotency_key)
                        } else {
                            StreamRegistrationInvocation::Remote(finished_key)
                        },
                        result: Err(SessionFailure::Invocation),
                    },
                ))),
                summary: None,
                tool_contract: None,
            })
            .await
            .unwrap();
        if committed {
            oplog.commit(CommitLevel::Always).await.unwrap();
        }
        if fenced {
            producer.poison_refused(&test_fence());
        } else {
            producer.poison();
        }
        let proof_journal = FinishedJournal {
            index: committed.then_some(index),
            hide_first: false,
            reads: AtomicU64::new(0),
        };
        let proof = StreamSession::has_committed_finished_for(
            producer.as_ref(),
            &proof_journal,
            &identity.invocation,
            &StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        )
        .await;
        if same_fingerprint {
            assert_eq!(proof.unwrap(), committed);
        } else {
            assert!(proof.is_err());
        }
        let journal = Arc::new(FinishedJournal {
            index: committed.then_some(index),
            hide_first,
            reads: AtomicU64::new(0),
        });
        let streams = StreamSession::new(
            producer,
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [],
        )
        .with_consumer_journal(journal.clone());
        let result = streams
            .fail(SessionFailure::Invocation, "execution failed".into())
            .await;
        if fenced {
            assert!(matches!(result, Err(SessionError::Fenced(_))), "{result:?}");
        } else {
            assert_eq!(result.is_ok(), committed && same_fingerprint, "{result:?}");
        }
        assert_eq!(oplog.current_oplog_index().await, index);
        assert_eq!(
            journal.reads.load(Ordering::Relaxed),
            if !fenced && (hide_first || !committed) {
                2
            } else {
                1
            }
        );
        if !committed {
            assert_eq!(oplog.commit(CommitLevel::Always).await.unwrap().len(), 1);
        }
    }
}

#[test]
async fn finished_in_raw_suffix_is_visible_and_cached() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    let index = oplog
        .add(OplogEntry::StreamSession {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            record: OplogPayload::Inline(Box::new(StreamSessionRecord::Finished(
                StreamSessionFinishedRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: StreamRegistrationInvocation::Local(
                        identity.invocation.idempotency_key,
                    ),
                    result: Err(SessionFailure::Protocol("invalid frame".into())),
                },
            ))),
            summary: None,
            tool_contract: None,
        })
        .await
        .unwrap();

    assert_eq!(
        streams.persisted_finished().await.unwrap(),
        Some(Err(SessionFailure::Protocol("invalid frame".into())))
    );
    assert_eq!(oplog.take_read_ranges(), vec![(index, 1)]);
    assert_eq!(
        streams.persisted_finished().await.unwrap(),
        Some(Err(SessionFailure::Protocol("invalid frame".into())))
    );
    assert!(oplog.take_read_ranges().is_empty());
}

#[test]
#[test_r::timeout("30s")]
async fn session_failure_cause_survives_reconstruction_and_late_start_failure() {
    for cause in [
        SessionFailure::Invocation,
        SessionFailure::Interrupted(InterruptKind::Interrupt(Timestamp::now_utc().rounded())),
        SessionFailure::Interrupted(InterruptKind::EntityCancellation),
        SessionFailure::Protocol("input 7 arrived after its terminal".into()),
    ] {
        let identity = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let streams = StreamSession::new(
            producer.clone(),
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [],
        )
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
        match &cause {
            SessionFailure::Protocol(details) => {
                streams.fail_protocol(details.clone()).await.unwrap()
            }
            _ => streams
                .fail(cause.clone(), "the invocation's authoritative error".into())
                .await
                .unwrap(),
        }
        let finished_index = oplog.current_oplog_index().await;
        // Both start.rs failure paths may run after the invocation loop selected Invocation.
        streams
            .fail(
                SessionFailure::Protocol("late notification failure".into()),
                "late notification failure".into(),
            )
            .await
            .unwrap();
        assert_eq!(oplog.current_oplog_index().await, finished_index);
        assert_eq!(
            streams.persisted_finished().await.unwrap(),
            Some(Err(cause.clone()))
        );
        drop(streams);
        drop(producer);

        let reconstructed = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let streams = StreamSession::new(
            reconstructed,
            oplog.clone(),
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            [],
        )
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
        assert_eq!(
            streams.persisted_finished().await.unwrap(),
            Some(Err(cause.clone()))
        );
        streams
            .fail(
                SessionFailure::Protocol("late failure after reconstruction".into()),
                "late failure after reconstruction".into(),
            )
            .await
            .unwrap();
        assert_eq!(streams.wait_persisted_finished().await.unwrap(), Err(cause));
        assert_eq!(oplog.current_oplog_index().await, finished_index);
        let mut finished_count = 0;
        for (_, entry) in oplog
            .read_exact(TEST_READ, OplogIndex::INITIAL, finished_index.as_u64())
            .await
            .unwrap()
        {
            if let OplogEntry::StreamSession { record, .. } = entry
                && matches!(
                    oplog.download_payload(record).await.unwrap(),
                    StreamSessionRecord::Finished(_)
                )
            {
                finished_count += 1;
            }
        }
        assert_eq!(finished_count, 1);
    }
}

#[test]
async fn caller_attempt_is_random_v4_persisted_and_reused_after_restart() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    )
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));

    let attempt = streams.caller_attempt_id().await.unwrap();
    assert_eq!(attempt.0.get_version(), Some(uuid::Version::Random));
    assert!(!attempt.0.is_nil());
    assert_eq!(streams.caller_attempt_id().await.unwrap(), attempt);

    let restarted = StreamSession::new(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    )
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog)));
    assert_eq!(restarted.caller_attempt_id().await.unwrap(), attempt);
}

#[test]
#[test_r::timeout("30s")]
async fn completed_input_reconstruction_reuses_only_matching_registrations() {
    let owner = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        owner.environment_id,
        owner.agent_id,
        owner.fingerprint,
        None,
    )
    .await
    .unwrap();
    let key = StreamRegistrationInvocation::Local(owner.invocation.idempotency_key);
    let session = StreamSession::new(producer.clone(), oplog.clone(), key.clone(), [])
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
    let root = SchemaType::stream(Some(SchemaType::u8()));
    let graph = SchemaGraph::anonymous(root.clone());
    let (consumer, stream) =
        output_stream_pair(1, Arc::new(|| false), Box::pin(std::future::pending())).unwrap();
    drop(consumer);
    let original = session
        .materialize_agent_input(
            &SchemaValue::Stream(stream),
            &graph,
            &root,
            ComponentRevision::INITIAL,
        )
        .await
        .unwrap();
    wait_for_terminal_commit(&producer, original.mappings[0].handle.stream_id).await;
    session.complete().await.unwrap();
    let before = oplog.current_oplog_index().await;
    drop(session);
    drop(producer);

    let producer = DurableStreamStore::load(
        oplog.clone(),
        owner.environment_id,
        owner.agent_id,
        owner.fingerprint,
        None,
    )
    .await
    .unwrap();
    let session = StreamSession::new(producer, oplog.clone(), key, [])
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
    for mode in ["same", "newer-revision", "new-coordinate", "changed-schema"] {
        let (consumer, stream) =
            output_stream_pair(1, Arc::new(|| false), Box::pin(std::future::pending())).unwrap();
        drop(consumer);
        let (value, graph) = match mode {
            "new-coordinate" => (
                stream_union_value(stream),
                SchemaGraph::anonymous(union_with_stream_in_second_branch()),
            ),
            "changed-schema" => (
                SchemaValue::Stream(stream),
                SchemaGraph::anonymous(SchemaType::stream(Some(SchemaType::u32()))),
            ),
            _ => (SchemaValue::Stream(stream), graph.clone()),
        };
        let revision = match mode {
            "newer-revision" => ComponentRevision::INITIAL.next().unwrap(),
            _ => ComponentRevision::INITIAL,
        };
        let result = session
            .materialize_agent_input(&value, &graph, &graph.root, revision)
            .await;
        match mode {
            "same" | "newer-revision" => assert_eq!(result.unwrap().mappings, original.mappings),
            "new-coordinate" => assert!(result.err().unwrap().contains("SessionFinished")),
            "changed-schema" => assert!(result.err().unwrap().contains("RegistrationDivergence")),
            _ => unreachable!(),
        }
        assert_eq!(oplog.current_oplog_index().await, before);
    }
}

#[test]
#[test_r::timeout("30s")]
async fn root_forwarding_records_original_reader_before_local_and_rpc_destinations() {
    for remote in [false, true] {
        let owner = identity();
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            owner.environment_id,
            owner.agent_id,
            owner.fingerprint,
            None,
        )
        .await
        .unwrap();
        let root = SchemaType::stream(Some(SchemaType::u8()));
        let graph = SchemaGraph::anonymous(root.clone());
        let mut request = registration(
            &owner,
            StreamRegistrationCoordinate::Root {
                invocation_id: owner.invocation.clone(),
                root_kind: StreamRootKind::MethodInput,
                recursive_value_path: vec![],
            },
            StreamSourceKind::AgentHostedInput,
        );
        request.element_schema_fingerprint =
            schema_fingerprint_v1(&graph, Some(&SchemaType::u8())).unwrap();
        let handle = producer.register(None, request).await.unwrap().value;
        let mut target = owner.invocation.clone();
        target.idempotency_key = uuid::Uuid::from_u128(408).into();
        let destination = StreamSession::new(
            producer.clone(),
            oplog.clone(),
            if remote {
                StreamRegistrationInvocation::Remote(target.clone())
            } else {
                StreamRegistrationInvocation::Local(target.idempotency_key)
            },
            [],
        )
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
        let forwarded = forwarded_input(&destination, handle.clone()).await;
        let origin = forwarded.origin.clone();
        let reader_id = forwarded.reader_id.clone().await.unwrap();
        let forwarded = if remote {
            let endpoint = origin
                .endpoint(handle.clone(), 0, SessionStreamRole::Input)
                .await
                .unwrap();
            let converted = <DurableInputProducer as StreamProducer<
                crate::workerctx::default::Context,
            >>::try_into(
                Box::pin(DurableInputProducer::new(endpoint)),
                TypeId::of::<ForwardedDurableInput>(),
            )
            .ok()
            .unwrap()
            .downcast::<ForwardedDurableInput>()
            .ok()
            .unwrap();
            assert_eq!(converted.reader_id.clone().await.unwrap(), reader_id);
            assert_eq!(converted.origin.session_key, origin.session_key);
            *converted
        } else {
            forwarded
        };
        destination
            .materialize_agent_input(
                &SchemaValue::Stream(SchemaValueStream::from_host_endpoint(forwarded)),
                &graph,
                &root,
                ComponentRevision::INITIAL,
            )
            .await
            .unwrap();
        let (index, intent) = origin
            .current_control_metadata()
            .await
            .unwrap()
            .reader_forward_intent(reader_id)
            .unwrap()
            .cloned()
            .unwrap();
        let mapping = StreamSessionMappingRecord {
            transport_stream_id: 0,
            handle: handle.clone(),
            role: SessionStreamRole::Input,
        };
        assert_eq!(intent.reader_id, reader_id);
        assert_eq!(intent.session_key, origin.session_reference);
        assert_eq!(
            intent.destination,
            if remote {
                StreamReaderForwardDestination::InvocationInput {
                    invocation: target,
                    mapping: mapping.clone(),
                }
            } else {
                StreamReaderForwardDestination::SessionBinding {
                    session_key: destination.session_reference.clone(),
                    binding: StreamBindingRecord::foreign(&mapping),
                    publication: StreamReaderForwardPublication::InvocationInput,
                }
            }
        );
        let metadata = destination.current_control_metadata().await.unwrap();
        let destination_reader = metadata
            .reader_id(&StreamBindingRecord::foreign(&mapping))
            .unwrap();
        assert!(index < destination_reader.introducing_oplog_index);
        assert_eq!(metadata.topology_count(), 0);
        drop(metadata);

        let before_retry = oplog.current_oplog_index().await;
        for changed_destination in [false, true] {
            let destination = if changed_destination {
                StreamSession::new(
                    producer.clone(),
                    oplog.clone(),
                    StreamRegistrationInvocation::Local(uuid::Uuid::from_u128(409).into()),
                    [],
                )
            } else {
                destination.clone()
            };
            let input = origin
                .endpoint(handle.clone(), 0, SessionStreamRole::Input)
                .await
                .unwrap()
                .into_forwarded()
                .unwrap();
            let result = destination
                .materialize_agent_input(
                    &SchemaValue::Stream(SchemaValueStream::from_host_endpoint(input)),
                    &graph,
                    &root,
                    ComponentRevision::INITIAL,
                )
                .await;
            if changed_destination {
                assert!(
                    result
                        .err()
                        .unwrap()
                        .contains("different forwarding destination")
                );
            } else {
                assert_eq!(result.unwrap().mappings, vec![mapping.clone()]);
            }
            assert_eq!(oplog.current_oplog_index().await, before_retry);
        }
        let mut changed_handle = origin
            .endpoint(handle.clone(), 0, SessionStreamRole::Input)
            .await
            .unwrap()
            .into_forwarded()
            .unwrap();
        changed_handle.handle.producer_generation = OplogIndex::from_u64(99);
        let error = destination
            .materialize_agent_input(
                &SchemaValue::Stream(SchemaValueStream::from_host_endpoint(changed_handle)),
                &graph,
                &root,
                ComponentRevision::INITIAL,
            )
            .await
            .err()
            .unwrap();
        assert!(error.contains("original reader binding"));
        assert_eq!(oplog.current_oplog_index().await, before_retry);

        destination.complete().await.unwrap();
        let before_reconstruction = oplog.current_oplog_index().await;
        let origin_key = origin.session_reference.clone();
        let destination_key = destination.session_reference.clone();
        drop(origin);
        drop(destination);
        drop(producer);
        let producer = DurableStreamStore::load(
            oplog.clone(),
            owner.environment_id,
            owner.agent_id,
            owner.fingerprint,
            None,
        )
        .await
        .unwrap();
        let origin = StreamSession::new(producer.clone(), oplog.clone(), origin_key, []);
        origin.recover_session_mappings().await.unwrap();
        let destination = StreamSession::new(producer, oplog.clone(), destination_key, [])
            .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
        let input = origin
            .endpoint(handle, 0, SessionStreamRole::Input)
            .await
            .unwrap()
            .into_forwarded()
            .unwrap();
        let reconstructed = destination
            .materialize_agent_input(
                &SchemaValue::Stream(SchemaValueStream::from_host_endpoint(input)),
                &graph,
                &root,
                ComponentRevision::INITIAL,
            )
            .await
            .unwrap();
        assert_eq!(reconstructed.mappings, vec![mapping]);
        assert_eq!(oplog.current_oplog_index().await, before_reconstruction);
    }
}

#[test]
async fn local_reader_forwarding_reuses_only_retained_destinations_after_fork_and_revert() {
    for revert in [false, true] {
        for remote in [false, true] {
            for retained_stage in 0..3 {
                let owner = identity();
                let oplog = Arc::new(TestOplog::default());
                let producer = DurableStreamStore::load(
                    oplog.clone(),
                    owner.environment_id,
                    owner.agent_id,
                    owner.fingerprint,
                    None,
                )
                .await
                .unwrap();
                let root = SchemaType::stream(Some(SchemaType::u8()));
                let graph = SchemaGraph::anonymous(root.clone());
                let mut request = registration(
                    &owner,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: owner.invocation.clone(),
                        root_kind: StreamRootKind::MethodInput,
                        recursive_value_path: vec![],
                    },
                    StreamSourceKind::AgentHostedInput,
                );
                request.element_schema_fingerprint =
                    schema_fingerprint_v1(&graph, Some(&SchemaType::u8())).unwrap();
                let handle = producer.register(None, request).await.unwrap().value;
                let origin_reference =
                    StreamRegistrationInvocation::Local(owner.invocation.idempotency_key);
                let binding = persist_local_mapping(
                    &producer,
                    origin_reference.clone(),
                    &StreamSessionMappingRecord {
                        transport_stream_id: 7,
                        handle: handle.clone(),
                        role: SessionStreamRole::Input,
                    },
                )
                .await;
                let before_intent = oplog.current_oplog_index().await;
                let origin = StreamSession::open(
                    producer.clone(),
                    oplog.clone(),
                    origin_reference.clone(),
                    [binding.clone()],
                )
                .await
                .unwrap();
                let mut target = owner.invocation.clone();
                target.idempotency_key = uuid::Uuid::from_u128(408).into();
                let destination_reference = if remote {
                    StreamRegistrationInvocation::Remote(target)
                } else {
                    StreamRegistrationInvocation::Local(target.idempotency_key)
                };
                let destination = StreamSession::new(
                    producer.clone(),
                    oplog.clone(),
                    destination_reference.clone(),
                    [],
                )
                .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
                let endpoint = origin
                    .endpoint(handle.clone(), 0, SessionStreamRole::Input)
                    .await
                    .unwrap();
                let reader_id = endpoint.reader_id.clone().await.unwrap();
                destination
                    .materialize_agent_input(
                        &SchemaValue::Stream(SchemaValueStream::from_host_endpoint(endpoint)),
                        &graph,
                        &root,
                        ComponentRevision::INITIAL,
                    )
                    .await
                    .unwrap();
                let (intent_index, original_intent) = origin
                    .current_control_metadata()
                    .await
                    .unwrap()
                    .reader_forward_intent(reader_id)
                    .unwrap()
                    .cloned()
                    .unwrap();
                let cut_index = match retained_stage {
                    0 => before_intent,
                    1 => intent_index,
                    _ => oplog.current_oplog_index().await,
                };
                oplog.add(OplogEntry::recovery_succeeded()).await.unwrap();
                oplog.commit(CommitLevel::Always).await.unwrap();
                let source_owner = OwnedAgentId::new(owner.environment_id, &owner.agent_id);
                let mut target_owner = source_owner.clone();
                let target_fingerprint = if revert {
                    owner.fingerprint
                } else {
                    target_owner.agent_id =
                        crate::test_agent_id(&format!("{}-fork", target_owner.agent_id));
                    AgentFingerprint(Uuid::from_u128(456))
                };
                let cut = DurableStreamStore::prepare_fork_cut(
                    oplog.as_ref(),
                    (&source_owner, owner.fingerprint),
                    (&target_owner, target_fingerprint),
                    oplog.current_oplog_index().await,
                    cut_index,
                    None,
                    [0; 32],
                    revert,
                )
                .await
                .unwrap();
                let marker = DurableStreamOplogRecord::Session(
                    None,
                    Box::new(StreamSessionRecord::ForkCut(cut.clone())),
                )
                .into_inline_entry();
                let recovered_oplog = if revert {
                    oplog
                        .add_pair(
                            OplogEntry::revert(
                                cut.revert.unwrap(),
                                ComponentRevision::INITIAL,
                                Box::new(golem_common::model::caller::Caller::anonymous()),
                            ),
                            Box::new(move |_| marker),
                        )
                        .await
                        .unwrap();
                    oplog.clone()
                } else {
                    let copied = Arc::new(TestOplog::default());
                    for (_, entry) in oplog
                        .read_exact(TEST_READ, OplogIndex::INITIAL, cut_index.as_u64())
                        .await
                        .unwrap()
                    {
                        copied.add(entry).await.unwrap();
                    }
                    copied.add(marker).await.unwrap();
                    copied
                };
                recovered_oplog.commit(CommitLevel::Always).await.unwrap();
                let recovered = DurableStreamStore::load(
                    recovered_oplog.clone(),
                    target_owner.environment_id,
                    target_owner.agent_id,
                    target_fingerprint,
                    None,
                )
                .await
                .unwrap();
                let recovered_handle = recovered
                    .materialize_binding(&binding)
                    .await
                    .unwrap()
                    .handle;
                assert_ne!(recovered_handle, handle);
                let origin = StreamSession::open(
                    recovered.clone(),
                    recovered_oplog.clone(),
                    origin_reference,
                    [binding],
                )
                .await
                .unwrap();
                let destination = StreamSession::new(
                    recovered,
                    recovered_oplog.clone(),
                    destination_reference,
                    [],
                )
                .with_consumer_journal(Arc::new(TestConsumerJournal(recovered_oplog.clone())));
                let before = recovered_oplog.current_oplog_index().await;
                let _source_lock = origin.session_lock.lock().await;
                let input = origin
                    .endpoint(recovered_handle.clone(), 0, SessionStreamRole::Input)
                    .await
                    .unwrap();
                let result = tokio::time::timeout(
                    Duration::from_secs(5),
                    destination.materialize_agent_input(
                        &SchemaValue::Stream(SchemaValueStream::from_host_endpoint(input)),
                        &graph,
                        &root,
                        ComponentRevision::INITIAL,
                    ),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(
                    result.mappings[0].handle,
                    if retained_stage == 0 {
                        recovered_handle
                    } else {
                        handle
                    }
                );
                let metadata = origin.current_control_metadata().await.unwrap();
                let (recovered_index, intent) =
                    metadata.reader_forward_intent(reader_id).unwrap().unwrap();
                if retained_stage == 0 {
                    assert!(*recovered_index > before);
                } else {
                    assert_eq!(*recovered_index, intent_index);
                    assert_eq!(*intent, original_intent);
                }
                drop(metadata);
                assert_eq!(
                    destination
                        .current_control_metadata()
                        .await
                        .unwrap()
                        .topology_count(),
                    0
                );
                if retained_stage == 2 {
                    assert_eq!(recovered_oplog.current_oplog_index().await, before);
                }
            }
        }
    }
}

#[test]
#[test_r::timeout("30s")]
async fn forwarded_output_intents_survive_result_and_nested_publication_cuts() {
    async fn publish(
        destination: &StreamSession,
        origin: &StreamSession,
        source: DurableStreamHandle,
        parent: DurableStreamHandle,
        nested: bool,
        scalar: u32,
    ) -> Result<(), SessionError> {
        let value = SchemaValue::Tuple {
            elements: vec![
                SchemaValue::U32(scalar),
                SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
                    origin.endpoint(source, 0, SessionStreamRole::Input).await?,
                )),
            ],
        };
        let root = SchemaType::tuple(vec![
            SchemaType::u32(),
            SchemaType::stream(Some(SchemaType::u32())),
        ]);
        let graph = SchemaGraph::anonymous(root.clone());
        if nested {
            let (publisher, endpoint) = test_output_stream_pair(2).unwrap();
            publisher.publish_item(value).await.unwrap();
            publisher.publish_end().await.unwrap();
            let (nested_tx, _nested_rx) = mpsc::unbounded_channel();
            destination
                .drain_output(
                    PendingOwnedStreamDrain {
                        activity: None,
                        handle: parent,
                        endpoint,
                        element_type: root,
                        role: SessionStreamRole::Output,
                    },
                    Arc::new(graph),
                    nested_tx,
                )
                .await
        } else {
            destination
                .materialize_result(value, &graph, &root, ComponentRevision::INITIAL)
                .await
                .map(|_| ())
        }
    }

    for nested in [false, true] {
        for revert in [false, true] {
            for retained_stage in 0..if nested { 5 } else { 4 } {
                let owner = identity();
                let oplog = Arc::new(TestOplog::default());
                let producer = DurableStreamStore::load(
                    oplog.clone(),
                    owner.environment_id,
                    owner.agent_id,
                    owner.fingerprint,
                    None,
                )
                .await
                .unwrap();
                let source = producer
                    .register(
                        None,
                        ProducerRegistrationRequest {
                            element_schema_fingerprint: schema_fingerprint_v1(
                                &SchemaGraph::anonymous(SchemaType::u32()),
                                Some(&SchemaType::u32()),
                            )
                            .unwrap(),
                            ..registration(
                                &owner,
                                StreamRegistrationCoordinate::Root {
                                    invocation_id: owner.invocation.clone(),
                                    root_kind: StreamRootKind::MethodInput,
                                    recursive_value_path: vec![],
                                },
                                StreamSourceKind::AgentHostedInput,
                            )
                        },
                    )
                    .await
                    .unwrap()
                    .value;
                let origin_reference =
                    StreamRegistrationInvocation::Local(owner.invocation.idempotency_key);
                let source_binding = persist_local_mapping(
                    &producer,
                    origin_reference.clone(),
                    &StreamSessionMappingRecord {
                        transport_stream_id: 7,
                        handle: source.clone(),
                        role: SessionStreamRole::Input,
                    },
                )
                .await;
                let origin = StreamSession::open(
                    producer.clone(),
                    oplog.clone(),
                    origin_reference.clone(),
                    [source_binding.clone()],
                )
                .await
                .unwrap();
                let reader_id = origin
                    .current_control_metadata()
                    .await
                    .unwrap()
                    .reader_id(&source_binding)
                    .unwrap();
                let mut target = owner.invocation.clone();
                target.idempotency_key = uuid::Uuid::from_u128(410).into();
                let destination_reference = if nested {
                    StreamRegistrationInvocation::Remote(target.clone())
                } else {
                    StreamRegistrationInvocation::Local(target.idempotency_key)
                };
                let mut parent_request = registration(
                    &owner,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: target,
                        root_kind: StreamRootKind::MethodResult,
                        recursive_value_path: vec![StreamValuePathStep::TupleElement(9)],
                    },
                    StreamSourceKind::InvocationOutput,
                );
                parent_request.source_invocation = destination_reference.clone();
                let parent = producer.register(None, parent_request).await.unwrap().value;
                let parent_binding = persist_local_mapping(
                    &producer,
                    destination_reference.clone(),
                    &StreamSessionMappingRecord {
                        transport_stream_id: 46,
                        handle: parent.clone(),
                        role: SessionStreamRole::Output,
                    },
                )
                .await;
                let destination = StreamSession::open(
                    producer.clone(),
                    oplog.clone(),
                    destination_reference.clone(),
                    [parent_binding.clone()],
                )
                .await
                .unwrap();
                let before_intent = oplog.current_oplog_index().await;
                publish(
                    &destination,
                    &origin,
                    source.clone(),
                    parent.clone(),
                    nested,
                    37,
                )
                .await
                .unwrap();
                let (intent_index, intent) = origin
                    .current_control_metadata()
                    .await
                    .unwrap()
                    .reader_forward_intent(reader_id)
                    .unwrap()
                    .cloned()
                    .unwrap();
                let StreamReaderForwardDestination::SessionBinding {
                    session_key,
                    binding,
                    publication,
                } = &intent.destination
                else {
                    panic!("output forwarding must use an owner-journal binding")
                };
                assert_eq!(session_key, &destination_reference);
                assert_eq!(
                    publication,
                    &if nested {
                        let StreamRecordReference::Local(parent_stream) = parent_binding.source
                        else {
                            unreachable!()
                        };
                        StreamReaderForwardPublication::ProducerItem {
                            parent_stream,
                            sequence: 0,
                            handle_index: 0,
                        }
                    } else {
                        StreamReaderForwardPublication::InvocationResult { handle_index: 0 }
                    }
                );
                assert_eq!(binding.transport_stream_id, 47);
                assert_eq!(
                    binding.source,
                    StreamRecordReference::Foreign(source.clone())
                );
                let mapping_index = destination
                    .current_control_metadata()
                    .await
                    .unwrap()
                    .reader_id(binding)
                    .unwrap()
                    .introducing_oplog_index;
                let after_value = oplog.current_oplog_index().await;
                let after_item = if nested {
                    producer
                        .catch_up(parent.clone(), None)
                        .await
                        .unwrap()
                        .next()
                        .await
                        .unwrap()
                        .unwrap()
                        .offset
                        .producer_oplog_index()
                } else {
                    after_value
                };
                let cut_index = [
                    before_intent,
                    intent_index,
                    mapping_index,
                    after_value,
                    after_item,
                ][retained_stage];
                oplog.add(OplogEntry::recovery_succeeded()).await.unwrap();
                oplog.commit(CommitLevel::Always).await.unwrap();
                let source_owner = OwnedAgentId::new(owner.environment_id, &owner.agent_id);
                let mut target_owner = source_owner.clone();
                let fingerprint = if revert {
                    owner.fingerprint
                } else {
                    target_owner.agent_id =
                        crate::test_agent_id(&format!("{}-fork", target_owner.agent_id));
                    AgentFingerprint(Uuid::from_u128(456))
                };
                let cut = DurableStreamStore::prepare_fork_cut(
                    oplog.as_ref(),
                    (&source_owner, owner.fingerprint),
                    (&target_owner, fingerprint),
                    oplog.current_oplog_index().await,
                    cut_index,
                    None,
                    [0; 32],
                    revert,
                )
                .await
                .unwrap();
                let marker = DurableStreamOplogRecord::Session(
                    None,
                    Box::new(StreamSessionRecord::ForkCut(cut.clone())),
                )
                .into_inline_entry();
                let recovered_oplog = if revert {
                    oplog
                        .add_pair(
                            OplogEntry::revert(
                                cut.revert.unwrap(),
                                ComponentRevision::INITIAL,
                                Box::new(golem_common::model::caller::Caller::anonymous()),
                            ),
                            Box::new(move |_| marker),
                        )
                        .await
                        .unwrap();
                    oplog.clone()
                } else {
                    let copied = Arc::new(TestOplog::default());
                    for (_, entry) in oplog
                        .read_exact(TEST_READ, OplogIndex::INITIAL, cut_index.as_u64())
                        .await
                        .unwrap()
                    {
                        copied.add(entry).await.unwrap();
                    }
                    copied.add(marker).await.unwrap();
                    copied
                };
                recovered_oplog.commit(CommitLevel::Always).await.unwrap();
                let recovered = DurableStreamStore::load(
                    recovered_oplog.clone(),
                    target_owner.environment_id,
                    target_owner.agent_id,
                    fingerprint,
                    None,
                )
                .await
                .unwrap();
                let current_source = recovered
                    .materialize_binding(&source_binding)
                    .await
                    .unwrap()
                    .handle;
                let current_parent = recovered
                    .materialize_binding(&parent_binding)
                    .await
                    .unwrap()
                    .handle;
                let origin = StreamSession::open(
                    recovered.clone(),
                    recovered_oplog.clone(),
                    origin_reference,
                    [source_binding],
                )
                .await
                .unwrap();
                // No RPC route: committed replay cannot accidentally activate an old attachment.
                let destination = StreamSession::open(
                    recovered.clone(),
                    recovered_oplog.clone(),
                    destination_reference,
                    [parent_binding],
                )
                .await
                .unwrap();
                let before = recovered_oplog.current_oplog_index().await;
                let _source_lock = origin.session_lock.lock().await;
                if retained_stage >= 3 {
                    let error = publish(
                        &destination,
                        &origin,
                        current_source.clone(),
                        current_parent.clone(),
                        nested,
                        81,
                    )
                    .await
                    .unwrap_err();
                    assert!(
                        error.contains(if nested {
                            "EventConflict"
                        } else {
                            "RegistrationDivergence"
                        }),
                        "{error}"
                    );
                    assert_eq!(recovered_oplog.current_oplog_index().await, before);
                }
                let result = publish(
                    &destination,
                    &origin,
                    current_source.clone(),
                    current_parent.clone(),
                    nested,
                    37,
                )
                .await;
                let can_publish = retained_stage == 0 || retained_stage >= 3;
                if nested && !can_publish && !revert {
                    assert!(
                        result
                            .unwrap_err()
                            .contains("control routing is unavailable")
                    );
                    let head = recovered.stream_head(&current_parent).await.unwrap();
                    assert!(!head.closed && !head.cancelled);
                } else if nested {
                    result.unwrap();
                    let mut reader = recovered.catch_up(current_parent, None).await.unwrap();
                    let first = reader.next().await.unwrap().unwrap();
                    if can_publish {
                        assert_eq!(
                            first.nested_handles,
                            vec![if retained_stage == 0 {
                                current_source
                            } else {
                                source
                            }]
                        );
                    } else {
                        assert!(matches!(
                            first.payload,
                            CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Failed(
                                _
                            ))
                        ));
                    }
                } else if can_publish {
                    result.unwrap();
                    let result = local_result(&destination).await.unwrap().unwrap();
                    assert_eq!(
                        result.stream_bindings[0].source,
                        StreamRecordReference::Foreign(if retained_stage == 0 {
                            current_source
                        } else {
                            source
                        })
                    );
                } else {
                    assert!(result.is_err());
                    assert!(local_result(&destination).await.unwrap().is_none());
                }
                let metadata = origin.current_control_metadata().await.unwrap();
                let (new_index, new_intent) =
                    metadata.reader_forward_intent(reader_id).unwrap().unwrap();
                if retained_stage == 0 {
                    assert!(*new_index > before);
                } else {
                    assert_eq!(*new_index, intent_index);
                    assert_eq!(*new_intent, intent);
                }
                if retained_stage == 3 {
                    assert_eq!(recovered_oplog.current_oplog_index().await, before);
                }
            }
        }
    }
}

#[test]
#[test_r::timeout("30s")]
async fn nested_forwarding_respects_recovery_and_concurrent_terminal_fences() {
    struct FailingJournal;
    #[async_trait::async_trait]
    impl DurableStreamConsumerJournal for FailingJournal {
        async fn commit(&self) -> Result<(), SessionError> {
            Err("injected journal failure".into())
        }
        async fn committed_finished_index(
            &self,
            _: &StreamSessionKey,
        ) -> Result<Option<OplogIndex>, SessionError> {
            Ok(None)
        }
    }
    for mode in [
        "recover",
        "cancel",
        "cancel_failed_activation",
        "terminal_failure",
        "journal_failure",
        "already_terminal",
    ] {
        let remote = identity();
        let remote_oplog = Arc::new(TestOplog::default());
        let source = DurableStreamStore::load(
            remote_oplog.clone(),
            remote.environment_id,
            remote.agent_id,
            remote.fingerprint,
            None,
        )
        .await
        .unwrap();
        let handle = source
            .register(
                None,
                ProducerRegistrationRequest {
                    element_schema_fingerprint: schema_fingerprint_v1(
                        &SchemaGraph::anonymous(SchemaType::u32()),
                        Some(&SchemaType::u32()),
                    )
                    .unwrap(),
                    ..registration(
                        &remote,
                        StreamRegistrationCoordinate::Root {
                            invocation_id: remote.invocation.clone(),
                            root_kind: StreamRootKind::MethodInput,
                            recursive_value_path: vec![],
                        },
                        StreamSourceKind::AgentHostedInput,
                    )
                },
            )
            .await
            .unwrap()
            .value;
        let mut owner = identity();
        owner.agent_id = crate::test_agent_id(&format!("{}-consumer", owner.agent_id));
        owner.invocation.callee = owner.agent_id;
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            owner.environment_id,
            owner.agent_id,
            owner.fingerprint,
            None,
        )
        .await
        .unwrap();
        let reference = StreamRegistrationInvocation::Remote(remote.invocation.clone());
        let mut parent_request = registration(
            &owner,
            StreamRegistrationCoordinate::Root {
                invocation_id: remote.invocation.clone(),
                root_kind: StreamRootKind::MethodResult,
                recursive_value_path: vec![],
            },
            StreamSourceKind::InvocationOutput,
        );
        parent_request.source_invocation = reference.clone();
        let parent = producer.register(None, parent_request).await.unwrap().value;
        let journal: Arc<dyn DurableStreamConsumerJournal> = if mode == "journal_failure" {
            Arc::new(FailingJournal)
        } else {
            Arc::new(TestConsumerJournal(oplog.clone()))
        };
        let destination = StreamSession::new(producer.clone(), oplog.clone(), reference, [])
            .with_consumer_invocation(owner.invocation.clone())
            .with_consumer_journal(journal)
            .with_auth_ctx(Arc::new(AuthCtx::System))
            .with_rpc(Arc::new(AttachedProducerRpc {
                producer: source.clone(),
                cancellation_owner: (mode == "terminal_failure").then(|| producer.clone()),
                stall_next_cancel: Default::default(),
                scripted_reads: Mutex::default(),
                pending_read: Mutex::default(),
                read_requests: Mutex::default(),
            }));
        let forwarded = forwarded_input(&destination, handle.clone()).await;
        let origin = forwarded.origin.clone();
        let reader_id = forwarded.reader_id.clone().await.unwrap();
        if mode == "already_terminal" {
            producer
                .cancel_open(
                    None,
                    parent.stream_id,
                    StreamTerminalAuthor::Host,
                    StreamTerminal::Failed(StreamError::Interrupted("producer stopped".into())),
                )
                .await
                .unwrap();
        }
        let before_remote = remote_oplog.current_oplog_index().await;
        let (release, released) = tokio::sync::oneshot::channel();
        let (entered, entering) = tokio::sync::oneshot::channel();
        let held = tokio::spawn({
            let source = source.clone();
            async move {
                source
                    .run_lifecycle(None, 0, move |_, _| async move {
                        entered.send(()).unwrap();
                        released.await.unwrap();
                        Ok::<_, StreamStoreError>(())
                    })
                    .await
            }
        });
        entering.await.unwrap();
        let (publisher, endpoint) = test_output_stream_pair(2).unwrap();
        publisher
            .publish_item(SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
                forwarded,
            )))
            .await
            .unwrap();
        publisher.publish_end().await.unwrap();
        let (nested_tx, mut nested_rx) = mpsc::unbounded_channel();
        let mut drain = tokio::spawn({
            let destination = destination.clone();
            let parent = parent.clone();
            async move {
                let element_type = SchemaType::stream(Some(SchemaType::u32()));
                destination
                    .drain_output(
                        PendingOwnedStreamDrain {
                            activity: None,
                            handle: parent,
                            endpoint,
                            element_type: element_type.clone(),
                            role: SessionStreamRole::Output,
                        },
                        Arc::new(SchemaGraph::anonymous(element_type)),
                        nested_tx,
                    )
                    .await
            }
        });
        if mode == "cancel" || mode == "cancel_failed_activation" {
            loop {
                let changed = producer.session_records_changed().notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if destination
                    .current_control_metadata()
                    .await
                    .unwrap()
                    .topology_count()
                    != 0
                {
                    break;
                }
                tokio::select! {
                    _ = changed => {},
                    outcome = &mut drain => panic!("drain finished before attachment preparation: {outcome:?}"),
                }
            }
            assert!(destination.session_lock.try_lock().is_err());
            producer
                .cancel_open(
                    None,
                    parent.stream_id,
                    StreamTerminalAuthor::Host,
                    StreamTerminal::Failed(StreamError::Interrupted("producer stopped".into())),
                )
                .await
                .unwrap();
            if mode == "cancel_failed_activation" {
                source.poison();
            }
        }
        release.send(()).unwrap();
        held.await.unwrap().unwrap();
        let result = drain.await.unwrap();
        assert!(nested_rx.try_recv().is_err());
        if mode == "terminal_failure" || mode == "journal_failure" {
            let error = result.unwrap_err();
            if mode == "terminal_failure" {
                assert_eq!(error, SessionError::RecoveryRequired);
            } else {
                assert!(error.contains("injected journal failure"));
            }
            if mode == "journal_failure" {
                // A local journal error propagates even when the store could persist a terminal.
                assert!(!producer.stream_head(&parent).await.unwrap().closed);
                assert_eq!(remote_oplog.current_oplog_index().await, before_remote);
            }
            let recovered = DurableStreamStore::load(
                oplog,
                owner.environment_id,
                owner.agent_id,
                owner.fingerprint,
                None,
            )
            .await
            .unwrap();
            let head = recovered.stream_head(&parent).await.unwrap();
            assert!(!head.closed && !head.cancelled);
        } else if mode == "recover" {
            result.unwrap();
            let mapping = destination
                .mapping_for_reference(
                    &StreamRecordReference::Foreign(handle.clone()),
                    SessionStreamRole::Output,
                )
                .unwrap();
            let cut_index = destination
                .current_control_metadata()
                .await
                .unwrap()
                .reader_id(&StreamBindingRecord::foreign(&mapping))
                .unwrap()
                .introducing_oplog_index;
            let original_intent = origin
                .current_control_metadata()
                .await
                .unwrap()
                .reader_forward_intent(reader_id)
                .unwrap()
                .cloned()
                .unwrap();
            let parent_binding = producer
                .local_binding(0, &parent, SessionStreamRole::Output)
                .await
                .unwrap();
            let owner_id = OwnedAgentId::new(owner.environment_id, &owner.agent_id);
            let cut = DurableStreamStore::prepare_fork_cut(
                oplog.as_ref(),
                (&owner_id, owner.fingerprint),
                (&owner_id, owner.fingerprint),
                oplog.current_oplog_index().await,
                cut_index,
                None,
                [0; 32],
                true,
            )
            .await
            .unwrap();
            let marker = DurableStreamOplogRecord::Session(
                None,
                Box::new(StreamSessionRecord::ForkCut(cut.clone())),
            )
            .into_inline_entry();
            oplog
                .add_pair(
                    OplogEntry::revert(
                        cut.revert.unwrap(),
                        ComponentRevision::INITIAL,
                        Box::new(golem_common::model::caller::Caller::anonymous()),
                    ),
                    Box::new(move |_| marker),
                )
                .await
                .unwrap();
            oplog.commit(CommitLevel::Always).await.unwrap();
            let recovered = DurableStreamStore::load(
                oplog.clone(),
                owner.environment_id,
                owner.agent_id,
                owner.fingerprint,
                None,
            )
            .await
            .unwrap();
            let parent = recovered
                .materialize_binding(&parent_binding)
                .await
                .unwrap()
                .handle;
            let origin = StreamSession::new(
                recovered.clone(),
                oplog.clone(),
                origin.session_reference.clone(),
                origin.materialized_mappings(),
            );
            let destination = StreamSession::new(
                recovered.clone(),
                oplog.clone(),
                destination.session_reference.clone(),
                [],
            )
            .with_consumer_invocation(owner.invocation.clone())
            .with_consumer_journal(Arc::new(TestConsumerJournal(oplog)))
            .with_auth_ctx(Arc::new(AuthCtx::System))
            .with_rpc(destination.rpc.clone().unwrap());
            destination.recover_session_mappings().await.unwrap();
            assert_eq!(
                destination.mapping(mapping.transport_stream_id),
                Some(mapping.clone())
            );
            assert_eq!(
                destination
                    .current_control_metadata()
                    .await
                    .unwrap()
                    .topology_count(),
                0
            );
            let before_remote = remote_oplog.current_oplog_index().await;
            let (publisher, endpoint) = test_output_stream_pair(2).unwrap();
            publisher
                .publish_item(SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
                    origin
                        .endpoint(handle.clone(), 0, SessionStreamRole::Input)
                        .await
                        .unwrap(),
                )))
                .await
                .unwrap();
            publisher.publish_end().await.unwrap();
            let (nested_tx, mut nested_rx) = mpsc::unbounded_channel();
            let element_type = SchemaType::stream(Some(SchemaType::u32()));
            destination
                .drain_output(
                    PendingOwnedStreamDrain {
                        activity: None,
                        handle: parent.clone(),
                        endpoint,
                        element_type: element_type.clone(),
                        role: SessionStreamRole::Output,
                    },
                    Arc::new(SchemaGraph::anonymous(element_type)),
                    nested_tx,
                )
                .await
                .unwrap();
            let mut reader = recovered.catch_up(parent, None).await.unwrap();
            assert_eq!(
                reader.next().await.unwrap().unwrap().nested_handles,
                vec![handle.clone()]
            );
            assert!(nested_rx.try_recv().is_err());
            assert_eq!(
                destination.mapping(mapping.transport_stream_id),
                Some(mapping.clone())
            );
            let key = destination
                .attachment_key(&handle, destination.reader_epoch().await.unwrap())
                .unwrap();
            assert_eq!(key.epoch, 2);
            assert_eq!(
                destination
                    .topology_state(&key, Some(&mapping))
                    .await
                    .unwrap(),
                ConsumerAttachmentStatus::Active
            );
            assert!(
                source
                    .has_active_attachment(&destination.session_key, &handle)
                    .await
                    .unwrap()
            );
            assert!(remote_oplog.current_oplog_index().await > before_remote);
            let metadata = origin.current_control_metadata().await.unwrap();
            assert_eq!(
                metadata.reader_forward_intent(reader_id).unwrap().unwrap(),
                &original_intent
            );
        } else {
            if mode == "cancel_failed_activation" {
                let error = result.unwrap_err();
                assert!(
                    matches!(&error, SessionError::Failed(details) if details.contains("Protocol error: RecoveryRequired")),
                    "{error:?}"
                );
            } else {
                result.unwrap();
            }
            let mut reader = producer.catch_up(parent, None).await.unwrap();
            let terminal = reader.next().await.unwrap().unwrap();
            assert!(matches!(
                terminal.payload,
                CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Failed(
                    StreamError::Interrupted(_)
                ))
            ));
            assert!(reader.next().await.unwrap().is_none());
            if mode == "already_terminal" {
                assert_eq!(remote_oplog.current_oplog_index().await, before_remote);
            }
            // Cancellation did not poison the owner or disable its writer.
            producer
                .register(
                    None,
                    registration(
                        &owner,
                        StreamRegistrationCoordinate::Root {
                            invocation_id: owner.invocation.clone(),
                            root_kind: StreamRootKind::MethodResult,
                            recursive_value_path: vec![StreamValuePathStep::TupleElement(7)],
                        },
                        StreamSourceKind::InvocationOutput,
                    ),
                )
                .await
                .unwrap();
        }
    }
}

#[test]
async fn forwarded_root_input_and_direct_result_preserve_the_complete_handle() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let element_type = SchemaType::u32();
    let graph = SchemaGraph::anonymous(element_type.clone());
    let fingerprint = schema_fingerprint_v1(&graph, Some(&element_type)).unwrap();
    let source_coordinate = StreamRegistrationCoordinate::Root {
        invocation_id: identity.invocation.clone(),
        root_kind: StreamRootKind::MethodInput,
        recursive_value_path: vec![StreamValuePathStep::ListElement(7)],
    };
    let mut request = registration(
        &identity,
        source_coordinate,
        StreamSourceKind::AgentHostedInput,
    );
    request.element_schema_fingerprint = fingerprint;
    request.session_mapping = Some(StreamSessionMapping {
        session_key: identity.invocation.clone(),
        attachment_id: AttachmentId::primary(
            identity.environment_id,
            &identity.agent_id,
            &identity.invocation.idempotency_key,
        )
        .unwrap(),
        role: SessionStreamRole::Input,
    });
    let original = producer.register(None, request).await.unwrap().value;
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [StreamSessionMappingRecord {
            transport_stream_id: 0,
            handle: original.clone(),
            role: SessionStreamRole::Input,
        }],
    )
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog.clone())));
    let root_type = SchemaType::stream(Some(element_type));

    let input = SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
        forwarded_input(&streams, original.clone()).await,
    ));
    let input = streams
        .materialize_agent_input(
            &input,
            &graph,
            &root_type,
            golem_common::model::component::ComponentRevision::INITIAL,
        )
        .await
        .unwrap();
    assert_eq!(input.mappings.len(), 1);
    assert_eq!(input.mappings[0].handle, original);
    assert!(
        producer
            .handle_for_coordinate(&StreamRegistrationCoordinate::Root {
                invocation_id: identity.invocation.clone(),
                root_kind: StreamRootKind::MethodInput,
                recursive_value_path: Vec::new(),
            })
            .await
            .unwrap()
            .is_none()
    );

    let result = SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
        streams
            .endpoint(original.clone(), 0, SessionStreamRole::Input)
            .await
            .unwrap(),
    ));
    streams
        .materialize_result(
            result,
            &graph,
            &root_type,
            golem_common::model::component::ComponentRevision::INITIAL,
        )
        .await
        .unwrap();
    let persisted = local_result(&streams).await.unwrap().unwrap();
    assert_eq!(
        persisted.stream_bindings[0].source,
        StreamRecordReference::Foreign(original.clone())
    );

    streams
        .complete_or_defer_for_forwarded_inputs()
        .await
        .unwrap();
    assert_eq!(streams.persisted_finished().await.unwrap(), None);
    producer
        .end(
            None,
            original.stream_id,
            0,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();
    streams
        .complete_or_defer_for_forwarded_inputs()
        .await
        .unwrap();
    assert_eq!(streams.persisted_finished().await.unwrap(), Some(Ok(())));

    assert!(
        producer
            .handle_for_coordinate(&StreamRegistrationCoordinate::Root {
                invocation_id: identity.invocation.clone(),
                root_kind: StreamRootKind::MethodResult,
                recursive_value_path: Vec::new(),
            })
            .await
            .unwrap()
            .is_none()
    );

    let read_endpoint = streams
        .endpoint(original.clone(), 1, SessionStreamRole::Input)
        .await
        .unwrap();
    assert_eq!(
        read_endpoint.into_forwarded().err().unwrap(),
        "cannot forward a durable input stream after reading from it"
    );

    let mut journaled_endpoint = streams
        .endpoint(original.clone(), 0, SessionStreamRole::Input)
        .await
        .unwrap();
    journaled_endpoint
        .journal
        .push_back(CommittedProducerStreamEvent {
            stream_id: original.stream_id,
            producer_sequence: 0,
            offset: golem_common::model::durable_stream::StreamOffset::new(OplogIndex::INITIAL, 0),
            packed_u8_batch_end: None,
            terminal_author: None,
            terminal_origin: None,
            nested_handles: Vec::new(),
            nested_references: Vec::new(),
            payload: CommittedProducerStreamEventPayload::PackedU8(0),
        });
    assert_eq!(
        journaled_endpoint.into_forwarded().err().unwrap(),
        "cannot forward a durable input stream after reading from it"
    );
}

#[test]
async fn schema_mismatch_does_not_consume_forwarded_stream() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let source_element_type = SchemaType::u32();
    let source_graph = SchemaGraph::anonymous(source_element_type.clone());
    let mut request = registration(
        &identity,
        StreamRegistrationCoordinate::Root {
            invocation_id: identity.invocation.clone(),
            root_kind: StreamRootKind::MethodResult,
            recursive_value_path: Vec::new(),
        },
        StreamSourceKind::InvocationOutput,
    );
    request.element_schema_fingerprint =
        schema_fingerprint_v1(&source_graph, Some(&source_element_type)).unwrap();
    let handle = producer.register(None, request).await.unwrap().value;
    let mut second_request = registration(
        &identity,
        StreamRegistrationCoordinate::Root {
            invocation_id: identity.invocation.clone(),
            root_kind: StreamRootKind::MethodResult,
            recursive_value_path: vec![StreamValuePathStep::TupleElement(1)],
        },
        StreamSourceKind::InvocationOutput,
    );
    second_request.element_schema_fingerprint =
        schema_fingerprint_v1(&source_graph, Some(&source_element_type)).unwrap();
    let second_handle = producer.register(None, second_request).await.unwrap().value;
    let mappings = [
        StreamSessionMappingRecord {
            transport_stream_id: 0,
            handle: handle.clone(),
            role: SessionStreamRole::Input,
        },
        StreamSessionMappingRecord {
            transport_stream_id: 1,
            handle: second_handle.clone(),
            role: SessionStreamRole::Input,
        },
    ];
    for mapping in &mappings {
        persist_mapping(
            &producer,
            StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
            mapping,
        )
        .await;
    }
    let streams = StreamSession::new(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        mappings,
    )
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog)));
    let stream =
        SchemaValueStream::from_host_endpoint(forwarded_input(&streams, handle.clone()).await);
    let mismatched_element_type = SchemaType::string();
    let mismatched_graph = SchemaGraph::anonymous(mismatched_element_type.clone());

    let error = streams
        .materialize_result(
            SchemaValue::Stream(stream.clone()),
            &mismatched_graph,
            &SchemaType::stream(Some(mismatched_element_type.clone())),
            golem_common::model::component::ComponentRevision::INITIAL,
        )
        .await
        .unwrap_err();

    assert!(error.contains("does not match the result stream schema"));
    assert!(
        stream
            .with_host_endpoint::<ForwardedDurableInput, _>(|_| ())
            .is_ok()
    );

    let endpoint_stream = SchemaValueStream::from_host_endpoint(
        streams
            .endpoint(handle, 0, SessionStreamRole::Input)
            .await
            .unwrap(),
    );
    let error = streams
        .materialize_result(
            SchemaValue::Stream(endpoint_stream.clone()),
            &mismatched_graph,
            &SchemaType::stream(Some(mismatched_element_type)),
            golem_common::model::component::ComponentRevision::INITIAL,
        )
        .await
        .unwrap_err();

    assert!(error.contains("does not match the result stream schema"));
    assert!(
        endpoint_stream
            .with_host_endpoint::<DurableInputEndpoint, _>(|_| ())
            .is_ok()
    );

    let second_stream =
        SchemaValueStream::from_host_endpoint(forwarded_input(&streams, second_handle).await);
    let tuple_root = SchemaType::tuple(vec![
        SchemaType::stream(Some(source_element_type.clone())),
        SchemaType::stream(Some(SchemaType::string())),
    ]);
    let tuple_graph = SchemaGraph::anonymous(tuple_root.clone());
    let error = streams
        .materialize_result(
            SchemaValue::Tuple {
                elements: vec![
                    SchemaValue::Stream(endpoint_stream.clone()),
                    SchemaValue::Stream(second_stream.clone()),
                ],
            },
            &tuple_graph,
            &tuple_root,
            golem_common::model::component::ComponentRevision::INITIAL,
        )
        .await
        .unwrap_err();

    assert!(error.contains("does not match the result stream schema"));
    assert!(
        endpoint_stream
            .with_host_endpoint::<DurableInputEndpoint, _>(|_| ())
            .is_ok()
    );
    assert!(
        second_stream
            .with_host_endpoint::<ForwardedDurableInput, _>(|_| ())
            .is_ok()
    );

    let consumed = SchemaValueStream::from_host_endpoint(());
    consumed.take_host_endpoint::<()>().unwrap();
    let valid_tuple_root = SchemaType::tuple(vec![
        SchemaType::stream(Some(source_element_type.clone())),
        SchemaType::stream(Some(source_element_type)),
    ]);
    let valid_tuple_graph = SchemaGraph::anonymous(valid_tuple_root.clone());

    let error = streams
        .materialize_result(
            SchemaValue::Tuple {
                elements: vec![
                    SchemaValue::Stream(second_stream.clone()),
                    SchemaValue::Stream(consumed),
                ],
            },
            &valid_tuple_graph,
            &valid_tuple_root,
            golem_common::model::component::ComponentRevision::INITIAL,
        )
        .await
        .unwrap_err();

    assert!(error.contains("schema value stream was already transferred"));
    assert!(
        second_stream
            .with_host_endpoint::<ForwardedDurableInput, _>(|_| ())
            .is_ok()
    );

    let error = streams
        .materialize_result(
            SchemaValue::Tuple {
                elements: vec![
                    SchemaValue::Stream(second_stream.clone()),
                    SchemaValue::Stream(second_stream.clone()),
                ],
            },
            &valid_tuple_graph,
            &valid_tuple_root,
            golem_common::model::component::ComponentRevision::INITIAL,
        )
        .await
        .unwrap_err();

    assert!(error.contains("the same affine stream appeared more than once"));
    assert!(
        second_stream
            .with_host_endpoint::<ForwardedDurableInput, _>(|_| ())
            .is_ok()
    );
}

#[test]
async fn recovered_forward_reservation_does_not_publish_or_reallocate_its_slot() {
    use golem_common::base_model::durable_stream::{
        StreamReaderForwardDestination, StreamReaderForwardIntentRecord,
    };
    let owner = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        owner.environment_id,
        owner.agent_id,
        owner.fingerprint,
        None,
    )
    .await
    .unwrap();
    let mut handles = Vec::new();
    for field in [0, 1] {
        handles.push(
            producer
                .register(
                    None,
                    registration(
                        &owner,
                        StreamRegistrationCoordinate::Root {
                            invocation_id: owner.invocation.clone(),
                            root_kind: StreamRootKind::MethodInput,
                            recursive_value_path: vec![StreamValuePathStep::TupleElement(field)],
                        },
                        StreamSourceKind::AgentHostedInput,
                    ),
                )
                .await
                .unwrap()
                .value,
        );
    }
    let reader = persist_mapping(
        &producer,
        StreamRegistrationInvocation::Local(owner.invocation.idempotency_key),
        &StreamSessionMappingRecord {
            transport_stream_id: 0,
            handle: handles[0].clone(),
            role: SessionStreamRole::Input,
        },
    )
    .await;
    let destination = StreamRegistrationInvocation::Local(uuid::Uuid::from_u128(411).into());
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 47,
        handle: handles[0].clone(),
        role: SessionStreamRole::Output,
    };
    producer
        .append_session_record(
            None,
            StreamSessionRecord::ReaderForwardIntent(StreamReaderForwardIntentRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: StreamRegistrationInvocation::Local(owner.invocation.idempotency_key),
                reader_id: reader,
                destination: StreamReaderForwardDestination::SessionBinding {
                    session_key: destination.clone(),
                    binding: StreamBindingRecord::foreign(&mapping),
                    publication: StreamReaderForwardPublication::InvocationResult {
                        handle_index: 0,
                    },
                },
            }),
        )
        .await
        .unwrap();
    drop(producer);
    let producer = DurableStreamStore::load(
        oplog.clone(),
        owner.environment_id,
        owner.agent_id,
        owner.fingerprint,
        None,
    )
    .await
    .unwrap();
    let streams = StreamSession::new(producer.clone(), oplog, destination.clone(), []);
    assert!(streams.materialized_mappings().is_empty());
    let unrelated = streams
        .ensure_nested_mapping(None, handles[1].clone(), SessionStreamRole::Output)
        .await
        .unwrap();
    assert_eq!(unrelated.transport_stream_id, 48);
    assert!(streams.mapping(47).is_none());
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: destination,
                mapping: StreamBindingRecord::foreign(&mapping),
            }),
        )
        .await
        .unwrap();
    streams.recover_session_mappings().await.unwrap();
    assert_eq!(streams.mapping(47), Some(mapping));
    assert_eq!(streams.mapping(48), Some(unrelated));
}

#[test]
async fn forwarded_nested_stream_is_persisted_by_full_handle_without_re_registration() {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let element_type = SchemaType::u32();
    let graph = SchemaGraph::anonymous(element_type.clone());
    let forwarded = producer
        .register(
            None,
            ProducerRegistrationRequest {
                element_schema_fingerprint: schema_fingerprint_v1(&graph, Some(&element_type))
                    .unwrap(),
                ..registration(
                    &identity,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: identity.invocation.clone(),
                        root_kind: StreamRootKind::MethodInput,
                        recursive_value_path: Vec::new(),
                    },
                    StreamSourceKind::AgentHostedInput,
                )
            },
        )
        .await
        .unwrap()
        .value;
    let parent = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    )
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog)));
    let parent_binding = producer
        .local_binding(0, &parent, SessionStreamRole::Output)
        .await
        .unwrap();
    let StreamRecordReference::Local(parent_stream) = parent_binding.source else {
        unreachable!()
    };
    let forwarded_input = forwarded_input(&streams, forwarded.clone()).await;
    let origin = forwarded_input.origin.clone();
    let reader_id = forwarded_input.reader_id.clone().await.unwrap();
    let sibling_mapping = StreamSessionMappingRecord {
        transport_stream_id: 1,
        handle: forwarded.clone(),
        role: SessionStreamRole::Input,
    };
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: origin.session_reference.clone(),
                mapping: StreamBindingRecord::foreign(&sibling_mapping),
            }),
        )
        .await
        .unwrap();
    origin.insert_mapping(sibling_mapping.clone()).unwrap();
    let sibling_input = origin
        .endpoint_for_mapping(sibling_mapping, 0)
        .await
        .unwrap()
        .into_forwarded()
        .unwrap();
    let sibling_reader = sibling_input.reader_id.clone().await.unwrap();
    assert_ne!(reader_id, sibling_reader);
    let (owned_publisher, owned_endpoint) = test_output_stream_pair(1).unwrap();
    owned_publisher.publish_end().await.unwrap();
    let (publisher, endpoint) = test_output_stream_pair(4).unwrap();
    publisher
        .publish_item(SchemaValue::List { elements: vec![] })
        .await
        .unwrap();
    publisher
        .publish_item(SchemaValue::List {
            elements: vec![
                SchemaValue::Stream(SchemaValueStream::from_host_endpoint(owned_endpoint)),
                SchemaValue::Stream(SchemaValueStream::from_host_endpoint(forwarded_input)),
            ],
        })
        .await
        .unwrap();
    publisher
        .publish_item(SchemaValue::List {
            elements: vec![SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
                sibling_input,
            ))],
        })
        .await
        .unwrap();
    publisher.publish_end().await.unwrap();
    let (nested_tx, mut nested_rx) = mpsc::unbounded_channel();
    streams
        .drain_output(
            PendingOwnedStreamDrain {
                activity: None,
                handle: parent.clone(),
                endpoint,
                element_type: SchemaType::list(SchemaType::stream(Some(element_type))),
                role: SessionStreamRole::Output,
            },
            Arc::new(graph),
            nested_tx,
        )
        .await
        .unwrap();
    assert!(nested_rx.try_recv().is_ok());
    assert!(nested_rx.try_recv().is_err());
    assert_eq!(streams.mappings.read().unwrap().len(), 2);

    let metadata = origin.current_control_metadata().await.unwrap();
    let (_, intent) = metadata.reader_forward_intent(reader_id).unwrap().unwrap();
    let StreamReaderForwardDestination::SessionBinding {
        publication,
        binding,
        ..
    } = &intent.destination
    else {
        unreachable!()
    };
    assert_eq!(
        publication,
        &StreamReaderForwardPublication::ProducerItem {
            parent_stream,
            sequence: 1,
            handle_index: 1,
        }
    );
    let (_, sibling_intent) = metadata
        .reader_forward_intent(sibling_reader)
        .unwrap()
        .unwrap();
    let StreamReaderForwardDestination::SessionBinding {
        publication: sibling_publication,
        binding: sibling_binding,
        ..
    } = &sibling_intent.destination
    else {
        unreachable!()
    };
    assert_eq!(sibling_binding, binding);
    assert_eq!(
        sibling_publication,
        &StreamReaderForwardPublication::ProducerItem {
            parent_stream,
            sequence: 2,
            handle_index: 0,
        }
    );
    let original_publication = publication.clone();
    drop(metadata);

    let before_retry = streams.oplog.current_oplog_index().await;
    for publication in [
        original_publication.clone(),
        StreamReaderForwardPublication::ProducerItem {
            parent_stream,
            sequence: 2,
            handle_index: 1,
        },
        StreamReaderForwardPublication::ProducerItem {
            parent_stream,
            sequence: 1,
            handle_index: 0,
        },
    ] {
        let same_publication = publication == original_publication;
        let input = ForwardedDurableInput {
            handle: forwarded.clone(),
            origin: origin.clone(),
            reader_id: futures::future::ready(Ok(reader_id)).boxed().shared(),
        };
        let destination = streams.clone();
        let result = producer
            .run_admitted(None, 0, true, move |_, admission| async move {
                let _guard = destination.session_lock.clone().lock_owned().await;
                admission
                    .submit(move |_, context| async move {
                        input
                            .prepare_mapping_owned(
                                &context,
                                &destination,
                                SessionStreamRole::Output,
                                publication,
                            )
                            .await
                    })
                    .await
            })
            .await;
        if same_publication {
            result.unwrap();
        } else {
            assert!(
                result
                    .unwrap_err()
                    .contains("different forwarding destination")
            );
        }
        assert_eq!(streams.oplog.current_oplog_index().await, before_retry);
    }
    let mut reader = producer.catch_up(parent, None).await.unwrap();
    let event = reader.next().await.unwrap().unwrap();
    assert!(event.nested_handles.is_empty());
    let event = reader.next().await.unwrap().unwrap();
    assert_eq!(event.nested_handles[1], forwarded);
    assert!(matches!(
        event.nested_references.as_slice(),
        [
            StreamRecordReference::Local(_),
            StreamRecordReference::Foreign(_)
        ]
    ));
    let event = reader.next().await.unwrap().unwrap();
    assert_eq!(event.nested_handles, vec![forwarded]);
}

/// A session write that races the producer's retirement gets the retirement back as an error. It
/// used to panic as an "invalid record", and with `panic = "abort"` that took down every agent on
/// the executor, not just this session.
#[test]
async fn a_session_write_through_a_retired_producer_is_an_error_not_a_panic() {
    let source = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        source.environment_id,
        source.agent_id,
        source.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &source,
                StreamRegistrationCoordinate::Root {
                    invocation_id: source.invocation.clone(),
                    root_kind: StreamRootKind::MethodResult,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::InvocationOutput,
            ),
        )
        .await
        .unwrap()
        .value;
    let streams = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Remote(source.invocation.clone()),
        [],
    );

    // Retirement poisons the producer without latching any fence on the oplog.
    producer.poison();

    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 1,
        handle,
        role: SessionStreamRole::Output,
    };
    let record = StreamSessionRecord::Mapping(
        golem_common::model::durable_stream::StreamSessionMappingUpdateRecord {
            format_version: 1,
            session_key: StreamRegistrationInvocation::Remote(source.invocation.clone()),
            mapping: StreamBindingRecord::foreign(&mapping),
        },
    );
    let error = streams
        .append_record(None, record)
        .await
        .expect_err("a write through a retired producer must fail");
    assert_eq!(error, SessionError::RecoveryRequired);
}

#[derive(Default)]
struct SourcePollCounts {
    polls: AtomicU64,
    pending: AtomicU64,
    returned: AtomicU64,
    dropped: AtomicU64,
}

impl SourcePollCounts {
    fn assert_counts(&self, polls: u64, pending: u64, returned: u64, dropped: u64) {
        assert_eq!(self.polls.load(Ordering::SeqCst), polls);
        assert_eq!(self.pending.load(Ordering::SeqCst), pending);
        assert_eq!(self.returned.load(Ordering::SeqCst), returned);
        assert_eq!(self.dropped.load(Ordering::SeqCst), dropped);
    }
}

// Unit-local passive instrumentation of the supplied future, with no key or registry.
struct SourceFutureProbe<F> {
    future: Pin<Box<F>>,
    counts: Arc<SourcePollCounts>,
    entered: bool,
    pending_seen: bool,
    returned: bool,
}

impl<F> SourceFutureProbe<F> {
    fn new(future: F) -> (Self, Arc<SourcePollCounts>) {
        let counts = Arc::new(SourcePollCounts::default());
        (
            Self {
                future: Box::pin(future),
                counts: counts.clone(),
                entered: false,
                pending_seen: false,
                returned: false,
            },
            counts,
        )
    }
}

impl<F: Future> Future for SourceFutureProbe<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        this.entered = true;
        this.counts.polls.fetch_add(1, Ordering::SeqCst);
        let result = this.future.as_mut().poll(cx);
        match &result {
            Poll::Pending if !this.pending_seen => {
                this.pending_seen = true;
                this.counts.pending.fetch_add(1, Ordering::SeqCst);
            }
            Poll::Ready(_) => {
                this.returned = true;
                this.counts.returned.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }
        result
    }
}

impl<F> Drop for SourceFutureProbe<F> {
    fn drop(&mut self) {
        if self.entered && !self.returned {
            self.counts.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }
}

struct IgnoredWaitDrop(Arc<AtomicU64>);

impl Drop for IgnoredWaitDrop {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn ignored_wait_interrupt(
    polls: Arc<AtomicU64>,
    drops: Arc<AtomicU64>,
) -> BoxFuture<'static, InterruptKind> {
    let mark = IgnoredWaitDrop(drops);
    Box::pin(async move {
        let _mark = mark;
        polls.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    })
}

async fn external_inline_source_for_test() -> (StreamSession, DurableInputProducer) {
    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: Vec::new(),
                },
                StreamSourceKind::ExternalInlineInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let key = StreamRegistrationInvocation::Local(identity.invocation.idempotency_key);
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 1,
        handle: handle.clone(),
        role: SessionStreamRole::Input,
    };
    let binding = persist_local_mapping(&producer, key.clone(), &mapping).await;
    let streams = StreamSession::open(producer, oplog.clone(), key, [binding])
        .await
        .unwrap()
        .with_consumer_journal(Arc::new(TestConsumerJournal(oplog)));
    let mut endpoint = streams
        .endpoint(handle, 0, SessionStreamRole::Input)
        .await
        .unwrap();
    endpoint.reader_id.clone().await.unwrap();
    endpoint.reader = Some(streams.stream_reader(mapping, None).await.unwrap());
    assert_eq!(
        endpoint.reader.as_ref().unwrap().source_wait_wake(),
        SourceWaitWake::OnInput
    );
    assert!(!endpoint.opens_source());
    assert!(endpoint.journal.is_empty());
    assert_eq!(endpoint.consumer_read_ordinal, 0);
    (streams, DurableInputProducer::new(endpoint))
}

#[test]
#[test_r::timeout("5s")]
async fn first_source_wait_real_reader_pending_interrupt_and_drop() {
    let (_streams, mut input) = external_inline_source_for_test().await;
    let (mut guard, live_calls) = receive_guard_counts();
    let (stop, signal) = oneshot::channel();
    let kind = InterruptKind::Suspend(Timestamp::from(60_u64));
    guard.interrupt = Some(Box::pin(async move { signal.await.unwrap() }));
    let mut guard = Some(guard);
    let reader = input.input.reader.as_mut().unwrap();
    assert_eq!(reader.source_wait_wake(), SourceWaitWake::OnInput);
    let (native, counts) = SourceFutureProbe::new(reader.next());
    let mut wait = Box::pin(await_first_durable_source(native, &mut guard));
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(wait.as_mut().poll(&mut cx).is_pending());
    counts.assert_counts(1, 1, 0, 0);
    assert_eq!(live_calls.load(Ordering::Acquire), 1);
    stop.send(kind).unwrap();
    assert!(matches!(wait.as_mut().poll(&mut cx), Poll::Ready(Err(actual)) if actual == kind));
    drop(wait);
    counts.assert_counts(2, 1, 0, 1);
    assert_eq!(
        live_calls.load(Ordering::Acquire),
        1,
        "the helper borrows the caller's guard"
    );
    let (native, never_polled) = SourceFutureProbe::new(reader.next());
    drop(await_first_durable_source(native, &mut guard));
    never_polled.assert_counts(0, 0, 0, 0);
    assert_eq!(input.input.consumer_read_ordinal, 0);
    assert_eq!(live_calls.load(Ordering::Acquire), 1);
    drop(guard);
    assert_eq!(live_calls.load(Ordering::Acquire), 0);
}

#[test]
#[test_r::timeout("5s")]
async fn first_source_wait_preserves_ready_error_eof_and_branch_precedence() {
    let (streams, mut input) = external_inline_source_for_test().await;
    let handle = input.input.handle.clone();
    streams
        .producer
        .write_items(
            None,
            handle.stream_id,
            0,
            StreamItemsPayload::PackedU8(vec![17, 255]),
        )
        .await
        .unwrap();
    streams
        .producer
        .end(
            None,
            handle.stream_id,
            2,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();
    let (mut guard, live_calls) = receive_guard_counts();
    let kind = InterruptKind::Interrupt(Timestamp::from(61_u64));
    guard.interrupt = Some(Box::pin(std::future::ready(kind)));
    let mut guard = Some(guard);
    for position in 0..3 {
        let (native, counts) = SourceFutureProbe::new(input.input.reader.as_mut().unwrap().next());
        let event = await_first_durable_source(native, &mut guard)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match position {
            0 => assert!(matches!(
                event.payload,
                CommittedProducerStreamEventPayload::PackedU8(17)
            )),
            1 => assert!(matches!(
                event.payload,
                CommittedProducerStreamEventPayload::PackedU8(255)
            )),
            2 => assert!(matches!(
                event.payload,
                CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Finished)
            )),
            _ => unreachable!(),
        }
        counts.assert_counts(1, 0, 1, 0);
        assert_eq!(live_calls.load(Ordering::Acquire), 1);
    }
    let (native, counts) = SourceFutureProbe::new(input.input.reader.as_mut().unwrap().next());
    assert!(
        await_first_durable_source(native, &mut guard)
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    counts.assert_counts(1, 0, 1, 0);
    assert_eq!(input.input.consumer_read_ordinal, 0);
    // A real reader exhausted after End returns raw None, not another guest terminal.
    let read = input.input.receive(guard, None).await;
    assert!(
        input
            .finish_receive(read)
            .unwrap_err()
            .to_string()
            .contains("durable input stream source closed without a terminal event")
    );
    assert_eq!(live_calls.load(Ordering::Acquire), 0);

    let (_streams, mut input) = external_inline_source_for_test().await;
    let (mut guard, live_calls) = receive_guard_counts();
    guard.interrupt = Some(Box::pin(std::future::ready(kind)));
    let mut guard = Some(guard);
    let (native, counts) = SourceFutureProbe::new(input.input.reader.as_mut().unwrap().next());
    assert_eq!(
        await_first_durable_source(native, &mut guard)
            .await
            .unwrap_err(),
        kind
    );
    counts.assert_counts(1, 1, 0, 1);
    assert_eq!(live_calls.load(Ordering::Acquire), 1);
    // Selector-only ready source-error input. No reader, journal or recording algorithm is mocked.
    let (native, counts) = SourceFutureProbe::new(std::future::ready(Err::<
        Option<CommittedProducerStreamEvent>,
        _,
    >(
        StreamStoreError::InvalidHandle,
    )));
    // The previous ready interrupt was consumed; use the actual existing guard field anew.
    guard.as_mut().unwrap().interrupt = Some(Box::pin(std::future::ready(kind)));
    let error = await_first_durable_source(native, &mut guard)
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&error, StreamStoreError::InvalidHandle));
    let carrier = DurableReceiveError::from(SessionError::from(error));
    assert!(matches!(carrier, DurableReceiveError::Session(_)));
    counts.assert_counts(1, 0, 1, 0);
    drop(guard);
    assert_eq!(live_calls.load(Ordering::Acquire), 0);
}

#[test]
#[test_r::timeout("5s")]
async fn external_inline_demand_interrupt_preserves_ordinal_and_journal() {
    let (streams, mut input) = external_inline_source_for_test().await;
    let handle = input.input.handle.clone();
    let binding = streams.binding(input.input.transport_stream_id).unwrap();
    let reader_id = input.input.reader_id.clone().await.unwrap();
    let before = streams.oplog.current_oplog_index().await;
    let (mut guard, live_calls) = receive_guard_counts();
    let (stop, signal) = oneshot::channel();
    let kind = InterruptKind::Suspend(Timestamp::from(62_u64));
    // The external input wait is a classified passive wait, so the wait's interrupt applies and
    // the guard's is never polled.
    let wait_polls = Arc::new(AtomicU64::new(0));
    let wait_drops = Arc::new(AtomicU64::new(0));
    guard.interrupt = Some(ignored_wait_interrupt(
        wait_polls.clone(),
        wait_drops.clone(),
    ));
    let (mut suspension, owner, _timer) = receive_wait_for_test();
    suspension.interrupt = Box::pin(async move { signal.await.unwrap() });
    input.pending = Some(input.input.receive_observed(
        Some(guard),
        Some(suspension),
        StreamConsumerObservation::Host,
        1,
    ));
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(
        input
            .pending
            .as_mut()
            .unwrap()
            .as_mut()
            .poll(&mut cx)
            .is_pending()
    );
    assert_eq!(live_calls.load(Ordering::Acquire), 1);
    assert_eq!(wait_polls.load(Ordering::SeqCst), 0);
    assert_eq!(wait_drops.load(Ordering::SeqCst), 0);
    assert!(crate::worker::suspension::tests::eligible_now(&owner));
    stop.send(kind).unwrap();
    let result = input.pending.take().unwrap().await;
    let error = input.finish_receive(result).unwrap_err();
    assert_eq!(error.downcast_ref::<InterruptKind>(), Some(&kind));
    assert_eq!(input.input.consumer_read_ordinal, 0);
    assert_eq!(streams.oplog.current_oplog_index().await, before);
    assert_eq!(live_calls.load(Ordering::Acquire), 0);
    assert_eq!(wait_polls.load(Ordering::SeqCst), 0);
    assert_eq!(wait_drops.load(Ordering::SeqCst), 1);
    let history = streams.consumer_history(reader_id).await.unwrap();
    assert!(history.events.is_empty() && !history.terminal);
    assert!(
        !streams
            .has_journaled_consumer_terminal(&StreamSessionMappingRecord {
                transport_stream_id: binding.transport_stream_id,
                handle: handle.clone(),
                role: SessionStreamRole::Input,
            })
            .await
            .unwrap()
    );
    let entries = streams
        .oplog
        .read_exact(TEST_READ, OplogIndex::INITIAL, before.as_u64())
        .await
        .unwrap();
    assert!(!entries.values().any(|entry| matches!(
        entry,
        OplogEntry::Cancelled { .. } | OplogEntry::StreamTerminal { .. }
    )));
    drop(input);
    streams
        .producer
        .write_items(
            None,
            handle.stream_id,
            0,
            StreamItemsPayload::PackedU8(vec![17, 255]),
        )
        .await
        .unwrap();
    streams
        .producer
        .end(
            None,
            handle.stream_id,
            2,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();
    let reloaded = DurableStreamStore::load(
        streams.oplog.clone(),
        handle.producer_environment_id,
        handle.producer,
        handle.expected_producer_fingerprint,
        None,
    )
    .await
    .unwrap();
    let resumed_streams = StreamSession::open(
        reloaded,
        streams.oplog.clone(),
        streams.session_reference.clone(),
        [binding],
    )
    .await
    .unwrap()
    .with_consumer_journal(Arc::new(TestConsumerJournal(streams.oplog.clone())));
    let mut resumed = DurableInputProducer::new(
        resumed_streams
            .endpoint(handle, 0, SessionStreamRole::Input)
            .await
            .unwrap(),
    );
    assert_eq!(resumed.input.reader_id.clone().await.unwrap(), reader_id);
    assert!(matches!(
        resumed.receive_value(None).await.unwrap(),
        Some(DurableInputEvent::Item(SchemaValue::U8(17), id, 0)) if id == reader_id
    ));
    assert_eq!(resumed.input.consumer_read_ordinal, 1);
    assert!(matches!(
        resumed.receive_value(None).await.unwrap(),
        Some(DurableInputEvent::Item(SchemaValue::U8(255), id, 1)) if id == reader_id
    ));
    assert_eq!(resumed.input.consumer_read_ordinal, 2);
    assert!(matches!(
        resumed.receive_value(None).await.unwrap(),
        Some(DurableInputEvent::Terminal {
            terminal: StreamTerminal::Finished,
            ..
        })
    ));
    assert_eq!(resumed.input.consumer_read_ordinal, 3);
    let history = resumed_streams.consumer_history(reader_id).await.unwrap();
    assert_eq!(history.events.len(), 3);
    assert!(history.terminal);
    let positions = resumed_streams
        .consumer_history_positions(reader_id)
        .await
        .unwrap();
    assert_eq!(positions.len(), 2);
    let StreamSessionRecord::ConsumerItemValue(item) = resumed_streams
        .session_record_at(positions[0])
        .await
        .unwrap()
    else {
        panic!("expected packed consumer value");
    };
    assert_eq!(item.consumer_read_ordinal, 0);
    assert_eq!(item.reader_id, reader_id);
    assert_eq!(item.session_key, resumed_streams.session_reference);
    assert!(item.packed_u8 && item.value == vec![17, 255]);
    let StreamSessionRecord::ConsumerTerminal(terminal) = resumed_streams
        .session_record_at(positions[1])
        .await
        .unwrap()
    else {
        panic!("expected consumer terminal");
    };
    assert_eq!(terminal.consumer_read_ordinal, 2);
    assert_eq!(terminal.reader_id, reader_id);
    assert_eq!(terminal.session_key, resumed_streams.session_reference);
    assert!(matches!(terminal.terminal, StreamTerminal::Finished));

    // Source Ready must not drop an ignored wait before mandatory journal work completes.
    struct HeldJournal {
        oplog: Arc<dyn Oplog>,
        entered: tokio::sync::Notify,
        release: tokio::sync::Semaphore,
    }
    #[async_trait::async_trait]
    impl DurableStreamConsumerJournal for HeldJournal {
        async fn commit(&self) -> Result<(), SessionError> {
            self.entered.notify_one();
            self.release.acquire().await.unwrap().forget();
            self.oplog.commit(CommitLevel::Always).await.unwrap();
            Ok(())
        }
        async fn committed_finished_index(
            &self,
            _: &StreamSessionKey,
        ) -> Result<Option<OplogIndex>, SessionError> {
            Ok(None)
        }
    }
    let (streams, mut input) = external_inline_source_for_test().await;
    let journal = Arc::new(HeldJournal {
        oplog: streams.oplog.clone(),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Semaphore::new(0),
    });
    input.input.streams = streams.clone().with_consumer_journal(journal.clone());
    streams
        .producer
        .write_items(
            None,
            input.input.handle.stream_id,
            0,
            StreamItemsPayload::PackedU8(vec![17, 255]),
        )
        .await
        .unwrap();
    let (mut guard, live_calls) = receive_guard_counts();
    let (stop, signal) = oneshot::channel();
    let wait_polls = Arc::new(AtomicU64::new(0));
    let wait_drops = Arc::new(AtomicU64::new(0));
    guard.interrupt = Some(ignored_wait_interrupt(
        wait_polls.clone(),
        wait_drops.clone(),
    ));
    let (mut suspension, _owner, _timer) = receive_wait_for_test();
    suspension.interrupt = Box::pin(async move { signal.await.unwrap() });
    let mut receive = input.input.receive(Some(guard), Some(suspension));
    tokio::select! {
        biased;
        _ = journal.entered.notified() => {},
        _ = &mut receive => panic!("receive escaped its withheld real commit"),
    }
    assert_eq!(live_calls.load(Ordering::Acquire), 1);
    assert_eq!(wait_polls.load(Ordering::SeqCst), 0);
    assert_eq!(wait_drops.load(Ordering::SeqCst), 0);
    // Source selection ends the wait and drops its interrupt, so nothing can cancel the commit.
    assert!(stop.send(kind).is_err());
    assert!(receive.as_mut().poll(&mut cx).is_pending());
    assert_eq!(live_calls.load(Ordering::Acquire), 1);
    assert_eq!(wait_drops.load(Ordering::SeqCst), 0);
    journal.release.add_permits(1);
    assert!(matches!(
        input.finish_receive(receive.await).unwrap(),
        DurableInputEvent::Item(SchemaValue::U8(17), ..)
    ));
    assert_eq!(input.input.consumer_read_ordinal, 1);
    assert_eq!(live_calls.load(Ordering::Acquire), 0);
    assert_eq!(wait_polls.load(Ordering::SeqCst), 0);
    assert_eq!(wait_drops.load(Ordering::SeqCst), 1);
}

/// A stream session of `identity` over an oplog of jumps from index 1 to 4, behind the retention
/// layer at start 3, with the oplog of jumps.
async fn session_from_start_3(identity: &TestIdentity) -> (Arc<TestOplog>, StreamSession) {
    use crate::services::oplog::retention::test_oplog::{at, dated_entry, retained_handle};
    use futures::{StreamExt, TryStreamExt};

    let physical = Arc::new(TestOplog::default());
    futures::stream::iter(1..=4)
        .then(|index| physical.add(dated_entry(index)))
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let oplog = retained_handle(physical.clone(), identity.agent_id, at(3));
    let store = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let session = StreamSession::new(
        store,
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    );
    (physical, session)
}

/// The consumer journal of a reader walks the oplog from the retained start, not from index 1.
#[test]
async fn the_consumer_journal_walk_reads_from_the_retained_start() {
    use crate::services::oplog::retention::test_oplog::idx;

    let identity = identity();
    let (physical, session) = session_from_start_3(&identity).await;
    physical.take_read_ranges();
    let reader = LocalStreamReaderId {
        introducing_oplog_index: idx(3),
        binding_slot: 0,
    };
    assert_eq!(
        session.consumer_history_positions(reader).await,
        Ok(Vec::new())
    );
    assert_eq!(
        physical
            .take_read_ranges()
            .into_iter()
            .map(|(start, _)| start)
            .min(),
        Some(idx(3))
    );
}

/// The journal of a reader starts at the record that introduced it. For a reader introduced
/// below the retained start, the journal is expired with the start; for a reader introduced at
/// the start that the session does not know, the error is not the expired error.
#[test]
async fn the_consumer_journal_of_a_reader_introduced_below_the_retained_start_is_expired() {
    use crate::services::oplog::UnreadableOplog;
    use crate::services::oplog::retention::test_oplog::{expired, idx};

    let identity = identity();
    let (_, session) = session_from_start_3(&identity).await;
    let history = |introducing| {
        session.consumer_history(LocalStreamReaderId {
            introducing_oplog_index: idx(introducing),
            binding_slot: 0,
        })
    };
    assert!(matches!(
        history(2).await,
        Err(SessionError::Unreadable(unreadable))
            if unreadable == UnreadableOplog::new(&identity.agent_id, expired(3))
    ));
    assert!(matches!(history(3).await, Err(SessionError::Failed(_))));
}
