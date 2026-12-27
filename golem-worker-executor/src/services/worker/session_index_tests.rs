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

use uuid::Uuid;

use golem_common::model::InvocationId;

use super::*;
use crate::model::ExecutionStatus;
use crate::read_only_lock;
use crate::services::component::ComponentService;
use crate::services::oplog::{
    CommitLevel, CompressedOplogArchiveService, DurableStreamOplogRecord, MultiLayerOplog,
    MultiLayerOplogService, Oplog, OplogArchiveService, OplogService, PrimaryOplogService,
};
use crate::services::shard::ShardServiceDefault;
use crate::services::stream_session_index::{
    CONSUMER_JOURNAL_INDEX_PAGE_SIZE, METADATA_FIELD, Metadata,
};
use crate::storage::indexed::memory::InMemoryIndexedStorage;
use crate::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;
use async_trait::async_trait;
use futures::StreamExt;
use golem_common::model::InvocationRequestOperation;
use golem_common::model::RetryConfig;
use golem_common::model::StoredAgentInvocationPayload;
use golem_common::model::Timestamp;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::AgentMode;
use golem_common::model::application::ApplicationId;
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::durable_stream::{
    AttachmentId, AttemptId, LocalStreamReaderId, PersistedStreamInvocationDescriptor,
    ResumeAttemptDescriptor, StartAttemptDescriptor, StreamExportForkInitializedRecord,
    StreamForkCutRecord, StreamInvocationId, StreamRegistrationInvocation, StreamResumeOperation,
    StreamSessionAttachedRecord, StreamSessionDetachedRecord, StreamSessionExpiredRecord,
    StreamSessionExpiryPolicy, StreamSessionExpiryRefreshedRecord, StreamSessionFinishedRecord,
    StreamSessionPreparedRecord, StreamSessionRecord, StreamSessionRemoteResultRecord,
    StreamSessionResumeAttemptRecord,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::TraceId;
use golem_common::model::oplog::OplogPayload;
use golem_common::model::{AgentFingerprint, AgentMetadata, DurableStreamSessionIndex};
use golem_service_base::error::worker_executor::OplogFailure;
use golem_service_base::model::component::Component;
use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
use nonempty_collections::nev;
use std::sync::RwLock;
use test_r::test;

fn local_reader(introducing_oplog_index: OplogIndex, binding_slot: u32) -> LocalStreamReaderId {
    LocalStreamReaderId {
        introducing_oplog_index,
        binding_slot,
    }
}

pub(crate) struct UnusedComponentService;

#[async_trait]
#[golem_async_trait::region_simple]
impl ComponentService for UnusedComponentService {
    async fn get(
        &self,
        _engine: &wasmtime::Engine,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
        unreachable!()
    }

    async fn get_metadata(
        &self,
        _component_id: ComponentId,
        _forced_revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError> {
        unreachable!()
    }

    async fn resolve_component(
        &self,
        _component_reference: String,
        _resolving_environment: EnvironmentId,
        _resolving_application: ApplicationId,
        _resolving_account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        unreachable!()
    }

    async fn all_cached_metadata(&self) -> Vec<Component> {
        vec![]
    }

    async fn invalidate_all_metadata_for_environment(&self, _environment_id: EnvironmentId) {}
}

fn owned_agent(name: &str) -> OwnedAgentId {
    OwnedAgentId::new(EnvironmentId::new(), &crate::test_agent_id(name))
}

fn create_entry(
    id: &OwnedAgentId,
    mode: AgentMode,
    created_by: AccountId,
    fingerprint: AgentFingerprint,
) -> OplogEntry {
    OplogEntry::create(Box::new(golem_common::model::oplog::CreateParameters {
        standalone_tool: None,
        agent_id: id.agent_id,
        component_id: Some(golem_common::model::component::ComponentId(
            uuid::Uuid::nil(),
        )),
        agent_type_name: None,
        canonical_key: None,
        owner_kind: golem_common::model::agent::OwnerKind::ComponentAgent,
        agent_mode: mode,
        component_revision: ComponentRevision::INITIAL,
        env: vec![],
        environment_id: id.environment_id,
        created_by,
        parent: None,
        component_size: 100,
        initial_total_linear_memory_size: 100,
        initial_active_plugins: Default::default(),
        local_agent_config: vec![],
        constructor_parameters: None,
        instance_id: fingerprint.0,
        create_request: golem_common::model::oplog::CreateRequest::new(
            golem_common::model::oplog::CreateRequestKind::GetOrCreate,
            None,
            golem_common::model::caller::Caller::anonymous(),
            &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
        ),
        never_live: false,
    }))
}

fn local_registration(key: &StreamInvocationId) -> StreamRegistrationInvocation {
    StreamRegistrationInvocation::Local(key.idempotency_key)
}

fn remote_registration(key: &StreamInvocationId) -> StreamRegistrationInvocation {
    StreamRegistrationInvocation::Remote(key.clone())
}

#[test]
async fn cancellation_receipts_prune_recovery_catalogue_after_cold_reopen() {
    use golem_common::model::durable_stream::*;

    let (service, kv, oplog_service) = service_with_oplog().await;
    let owner = owned_agent("cancellation-consumer");
    let remote = owned_agent("cancellation-producer");
    let oplog = create_oplog(oplog_service.as_ref(), &owner).await;
    let key = session_key(&remote, &test_invocation_id("cancel-session".into()));
    let handle = DurableStreamHandle {
        format_version: DURABLE_STREAM_FORMAT_VERSION,
        stream_id: StreamId(uuid::Uuid::new_v4()),
        producer_environment_id: remote.environment_id,
        producer: remote.agent_id,
        expected_producer_fingerprint: key.callee_fingerprint,
        producer_generation: OplogIndex::NONE,
        source_invocation: key.clone(),
        component_revision: ComponentRevision::INITIAL,
        element_schema_fingerprint: golem_schema::schema::SchemaFingerprintV1([0; 32]),
    };
    let intent = StreamConsumerCancelIntentRecord {
        format_version: DURABLE_STREAM_FORMAT_VERSION,
        session_key: remote_registration(&key),
        consumer_invocation: key.idempotency_key,
        source: StreamRecordReference::Foreign(handle),
        epoch: 3,
        cancellation: StreamCancellationRequest {
            direction: SessionStreamRole::Output,
            side: StreamEndpointSide::Consumer,
            authored_by: StreamTerminalAuthor::Host,
            terminal: StreamTerminal::Failed(StreamError::Interrupted(
                "external cancellation".into(),
            )),
        },
    };
    append_session(
        oplog.as_ref(),
        StreamSessionRecord::ConsumerCancelIntent(intent.clone()),
    )
    .await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(
        service
            .lookup_durable_stream_recovery_metadata(
                &owner,
                AgentMode::Durable,
                test_fingerprint(),
            )
            .await
            .unwrap()
            .sessions
            .len(),
        1,
        "caller-side cancellation without Prepared must remain discoverable"
    );

    let mut wrong_intent = intent.clone();
    wrong_intent.epoch = 4;
    append_session(
        oplog.as_ref(),
        StreamSessionRecord::ConsumerCancelApplied(StreamConsumerCancelAppliedRecord {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            intent: wrong_intent,
        }),
    )
    .await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(
        service
            .lookup_durable_stream_recovery_metadata(
                &owner,
                AgentMode::Durable,
                test_fingerprint(),
            )
            .await
            .unwrap()
            .sessions
            .len(),
        1,
        "a receipt from another epoch must not retire the original obligation"
    );

    append_session(
        oplog.as_ref(),
        StreamSessionRecord::ConsumerCancelApplied(StreamConsumerCancelAppliedRecord {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            intent: intent.clone(),
        }),
    )
    .await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert!(
        service
            .lookup_durable_stream_recovery_metadata(
                &owner,
                AgentMode::Durable,
                test_fingerprint(),
            )
            .await
            .unwrap()
            .sessions
            .is_empty()
    );
    drop(service);
    let reopened = DefaultWorkerService::new(
        kv,
        Arc::new(ShardServiceDefault::new()),
        oplog_service,
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    assert!(
        reopened
            .lookup_durable_stream_recovery_metadata(
                &owner,
                AgentMode::Durable,
                test_fingerprint(),
            )
            .await
            .unwrap()
            .sessions
            .is_empty(),
        "cold recovery must not resurrect an acknowledged cancellation"
    );
    let history = reopened
        .lookup_durable_stream_control_metadata(
            &owner,
            AgentMode::Durable,
            test_fingerprint(),
            &key,
        )
        .await
        .unwrap();
    assert!(!history.has_cancellation_intents());
    assert!(!history.needs_recovery(&owner, &key));
}

#[test]
async fn committed_cancellation_probe_preserves_exact_authority_after_takeover() {
    for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        check_committed_cancellation_authority(mode).await;
    }
}

async fn check_committed_cancellation_authority(mode: AgentMode) {
    use crate::durable_host::durable_stream::{
        ConsumerAttachmentStatus, DbDirectStreamAttachmentConsumerProbe,
        StreamAttachmentConsumerProbe,
    };
    use golem_common::model::durable_stream::*;
    use golem_schema::schema::SchemaFingerprintV1;

    let (service, _, oplog_service) = service_with_oplog().await;
    let owner = owned_agent("cancel-authority");
    let remote = owned_agent("cancel-source");
    let key = session_key(&owner, &test_invocation_id("session".into()));
    let mut metadata = agent_metadata(&owner);
    metadata.fingerprint = key.callee_fingerprint;
    metadata.agent_mode = mode;
    let oplog = oplog_service
        .create_fresh(
            &mut oplog_service.lock_lifecycle(&owner.agent_id).await,
            &owner,
            mode,
            create_entry(&owner, mode, metadata.created_by, key.callee_fingerprint),
            metadata,
            stale_status(),
            suspended_status(),
            None,
        )
        .await
        .unwrap();
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 7,
        role: SessionStreamRole::Output,
        handle: DurableStreamHandle {
            format_version: 1,
            stream_id: StreamId(uuid::Uuid::new_v4()),
            producer_environment_id: remote.environment_id,
            producer: remote.agent_id,
            expected_producer_fingerprint: AgentFingerprint(remote.agent_id.as_uuid()),
            producer_generation: OplogIndex::NONE,
            source_invocation: session_key(&remote, &test_invocation_id("source".into())),
            component_revision: ComponentRevision::INITIAL,
            element_schema_fingerprint: SchemaFingerprintV1([0; 32]),
        },
    };
    let StreamSessionRecord::Prepared(prepared) = prepared_record(&owner, &key.idempotency_key)
    else {
        unreachable!()
    };
    let attachment_id = prepared.attempt.attachment_id;
    let attempt_id = prepared.attempt.attempt_id;
    let acceptance = prepared.acceptance();
    append_session(oplog.as_ref(), StreamSessionRecord::Prepared(prepared)).await;
    let pending = append_pending_invocation(oplog.as_ref(), &key.idempotency_key).await;
    append_session(
        oplog.as_ref(),
        StreamSessionRecord::Attached(StreamSessionAttachedRecord {
            format_version: 1,
            session_key: key.idempotency_key,
            acceptance,
            attachment_id,
            attempt_id,
            epoch: 1,
            pending_invocation_oplog_index: pending,
        }),
    )
    .await;
    append_session(
        oplog.as_ref(),
        StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
            format_version: 1,
            session_key: local_registration(&key),
            mapping: StreamBindingRecord::foreign(&mapping),
        }),
    )
    .await;
    let attachment = StreamAttachmentKey {
        attachment_id,
        stream_id: mapping.handle.stream_id,
        epoch: 1,
        session_key: key.clone(),
        producer_environment_id: remote.environment_id,
        producer: remote.agent_id,
        expected_producer_fingerprint: mapping.handle.expected_producer_fingerprint,
        consumer_environment_id: owner.environment_id,
        consumer: owner.agent_id,
        expected_consumer_fingerprint: key.callee_fingerprint,
        consumer_invocation: key.clone(),
    };
    let intent = StreamConsumerCancelIntentRecord {
        format_version: 1,
        session_key: remote_registration(&key),
        consumer_invocation: key.idempotency_key,
        source: StreamRecordReference::Foreign(mapping.handle.clone()),
        epoch: 1,
        cancellation: StreamCancellationRequest {
            direction: SessionStreamRole::Output,
            side: StreamEndpointSide::Consumer,
            authored_by: StreamTerminalAuthor::Host,
            terminal: StreamTerminal::Failed(StreamError::Interrupted(
                "committed external cancellation".into(),
            )),
        },
    };
    oplog.commit(CommitLevel::Always).await.unwrap();
    let probe =
        DbDirectStreamAttachmentConsumerProbe::new(Arc::new(service), oplog_service.clone());
    assert_eq!(
        probe
            .committed_cancellation_status(&attachment, &mapping, &intent)
            .await
            .unwrap(),
        ConsumerAttachmentStatus::Missing
    );
    append_session(
        oplog.as_ref(),
        StreamSessionRecord::ConsumerCancelIntent(StreamConsumerCancelIntentRecord {
            session_key: local_registration(&key),
            ..intent.clone()
        }),
    )
    .await;
    append_session(
        oplog.as_ref(),
        StreamSessionRecord::ResumeAttempt(StreamSessionResumeAttemptRecord {
            format_version: 1,
            session_key: key.idempotency_key,
            attempt: ResumeAttemptDescriptor {
                format_version: 1,
                operation: StreamResumeOperation::Takeover,
                session_key: key.clone(),
                attachment_id,
                expected_callee_fingerprint: key.callee_fingerprint,
                attempt_id: AttemptId::fresh(),
                expected_epoch: 1,
                effective_identity: vec![],
                cursors: vec![],
                live_join_buffer_events: 1,
            },
            accepted_epoch: 2,
        }),
    )
    .await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(
        probe
            .status_exact(&attachment, Some(&mapping))
            .await
            .unwrap(),
        ConsumerAttachmentStatus::EpochMismatch
    );
    let foreign = owned_agent("independent-consumer");
    let consumer_invocation = session_key(&foreign, &test_invocation_id("consumer".into()));
    let mut foreign_metadata = agent_metadata(&foreign);
    foreign_metadata.fingerprint = consumer_invocation.callee_fingerprint;
    foreign_metadata.agent_mode = mode;
    let foreign_oplog = oplog_service
        .create_fresh(
            &mut oplog_service.lock_lifecycle(&foreign.agent_id).await,
            &foreign,
            mode,
            create_entry(
                &foreign,
                mode,
                foreign_metadata.created_by,
                consumer_invocation.callee_fingerprint,
            ),
            foreign_metadata,
            stale_status(),
            suspended_status(),
            None,
        )
        .await
        .unwrap();
    let foreign_attachment = StreamAttachmentKey {
        consumer_environment_id: foreign.environment_id,
        consumer: foreign.agent_id,
        expected_consumer_fingerprint: consumer_invocation.callee_fingerprint,
        consumer_invocation,
        ..attachment.clone()
    };
    for record in [
        StreamSessionRecord::TopologyPrepared(StreamTopologyPreparedRecord {
            format_version: 1,
            session_key: key.clone(),
            attachment: foreign_attachment.clone(),
            mapping: mapping.clone(),
        }),
        StreamSessionRecord::TopologyActivated(StreamTopologyActivatedRecord {
            format_version: 1,
            session_key: key.clone(),
            attachment: foreign_attachment.clone(),
            mapping: mapping.clone(),
        }),
    ] {
        append_session(foreign_oplog.as_ref(), record).await;
    }
    foreign_oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(
        probe
            .status_exact(&foreign_attachment, Some(&mapping))
            .await
            .unwrap(),
        ConsumerAttachmentStatus::Active
    );
    let mut wrong_foreign_epoch = foreign_attachment;
    wrong_foreign_epoch.epoch = 2;
    assert_eq!(
        probe
            .status_exact(&wrong_foreign_epoch, Some(&mapping))
            .await
            .unwrap(),
        ConsumerAttachmentStatus::Missing
    );
    assert_eq!(
        probe
            .committed_cancellation_status(&attachment, &mapping, &intent)
            .await
            .unwrap(),
        ConsumerAttachmentStatus::Active
    );
    let mut changed = intent.clone();
    changed.cancellation.terminal =
        StreamTerminal::Failed(StreamError::Interrupted("unrecorded cancellation".into()));
    assert_eq!(
        probe
            .committed_cancellation_status(&attachment, &mapping, &changed)
            .await
            .unwrap(),
        ConsumerAttachmentStatus::Missing
    );
    let mut changed_mapping = mapping.clone();
    changed_mapping.transport_stream_id = 8;
    assert_eq!(
        probe
            .committed_cancellation_status(&attachment, &changed_mapping, &intent)
            .await
            .unwrap(),
        ConsumerAttachmentStatus::Missing
    );
    let mut changed_consumer = attachment.clone();
    changed_consumer.expected_consumer_fingerprint = AgentFingerprint::new();
    changed_consumer.consumer_invocation.callee_fingerprint =
        changed_consumer.expected_consumer_fingerprint;
    assert_eq!(
        probe
            .committed_cancellation_status(&changed_consumer, &mapping, &intent)
            .await
            .unwrap(),
        ConsumerAttachmentStatus::IncarnationMismatch
    );
}

fn test_fingerprint() -> AgentFingerprint {
    AgentFingerprint(uuid::Uuid::nil())
}

#[test]
#[test_r::timeout("30s")]
async fn source_loss_eof_does_not_advance_the_cascade_producer_prefix() {
    use crate::durable_host::durable_stream::{
        DbDirectStreamAttachmentConsumerProbe, StreamAttachmentConsumerProbe,
    };
    use golem_common::model::durable_stream::*;
    use golem_schema::schema::SchemaFingerprintV1;

    for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        let (_, kv, oplog_service) = service_with_oplog().await;
        let service = DefaultWorkerService::new(
            kv,
            Arc::new(ShardServiceDefault::new()),
            oplog_service.clone(),
            Arc::new(super::tests::IndexTestComponentService),
            Arc::new(GolemConfig::default()),
        );
        let consumer = owned_agent("overlay-consumer");
        let source = owned_agent("overlay-source");
        let invocation = session_key(&consumer, &test_invocation_id("consume".into()));
        let oplog = create_oplog_with_identity(
            oplog_service.as_ref(),
            &consumer,
            mode,
            invocation.callee_fingerprint,
        )
        .await;
        let handle = DurableStreamHandle {
            format_version: 1,
            stream_id: StreamId(uuid::Uuid::new_v4()),
            producer_environment_id: source.environment_id,
            producer: source.agent_id,
            expected_producer_fingerprint: AgentFingerprint::new(),
            producer_generation: OplogIndex::NONE,
            source_invocation: session_key(&source, &test_invocation_id("produce".into())),
            component_revision: ComponentRevision::INITIAL,
            element_schema_fingerprint: SchemaFingerprintV1([0; 32]),
        };
        let introducing_oplog_index = append_session(
            oplog.as_ref(),
            StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                format_version: 1,
                session_key: local_registration(&invocation),
                mapping: StreamBindingRecord {
                    transport_stream_id: 0,
                    source: StreamRecordReference::Foreign(handle.clone()),
                    role: SessionStreamRole::Input,
                },
            }),
        )
        .await;
        let reader_id = local_reader(introducing_oplog_index, 0);
        let attachment = StreamAttachmentKey {
            attachment_id: AttachmentId::primary(
                consumer.environment_id,
                &consumer.agent_id,
                &invocation.idempotency_key,
            )
            .unwrap(),
            stream_id: handle.stream_id,
            epoch: 1,
            session_key: invocation.clone(),
            producer_environment_id: source.environment_id,
            producer: source.agent_id,
            expected_producer_fingerprint: handle.expected_producer_fingerprint,
            consumer_environment_id: consumer.environment_id,
            consumer: consumer.agent_id,
            expected_consumer_fingerprint: invocation.callee_fingerprint,
            consumer_invocation: invocation.clone(),
        };
        let offset = StreamOffset::new(OplogIndex::from_u64(79), 0);
        append_session(
            oplog.as_ref(),
            StreamSessionRecord::SourceUnavailable(StreamSourceUnavailableRecord {
                format_version: 1,
                session_key: local_registration(&invocation),
                reader_id,
                source_offset: offset,
                consumer_read_ordinal: 0,
            }),
        )
        .await;
        oplog.commit(CommitLevel::Always).await.unwrap();
        let probe = DbDirectStreamAttachmentConsumerProbe::new(Arc::new(service), oplog_service);
        let before = probe
            .journal_inspection(&attachment)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.len(), 1);
        assert!(before[0].source_offsets.is_empty());
        assert_eq!(before[0].source_unavailable, Some(offset));

        append_session(
            oplog.as_ref(),
            StreamSessionRecord::ConsumerTerminal(StreamConsumerTerminalRecord {
                format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                observation: StreamConsumerObservation::Guest {
                    parent_start_index: None,
                    invocation: None,
                },
                reobserves: None,
                session_key: local_registration(&invocation),
                reader_id,
                source_offset: offset,
                consumer_read_ordinal: 0,
                authored_by: StreamTerminalAuthor::Protocol,
                terminal: StreamTerminal::Failed(StreamError::Interrupted(
                    "durable stream source unavailable".into(),
                )),
            }),
        )
        .await;
        oplog.commit(CommitLevel::Always).await.unwrap();
        let after = probe
            .journal_inspection(&attachment)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            after, before,
            "guest EOF must not acknowledge a missing producer item"
        );
    }
}

/// A producer asks for the state of an attachment while the storage fails the read of the consumer's
/// identity or of its session index. When the storage does not answer, the remote caller tries
/// again. When it refuses the read, the caller gets the error, because it would wait for ever.
#[test]
#[test_r::timeout("30s")]
async fn a_failed_read_of_the_consumer_probe_is_unavailable_unless_the_storage_refuses_it() {
    use crate::durable_host::durable_stream::{
        ConsumerAttachmentStatus, DbDirectStreamAttachmentConsumerProbe,
        StreamAttachmentConsumerProbe, StreamStoreError,
    };
    use crate::services::oplog::tests::ReadCountingIndexedStorage;
    use crate::services::rpc::DurableStreamRemoteError;
    use crate::storage::indexed::IndexedStorageError;
    use crate::storage::keyvalue::KeyValueStorageError;
    use golem_common::model::durable_stream::{StreamAttachmentKey, StreamId};

    let indexed = Arc::new(ReadCountingIndexedStorage::new());
    let oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            RetryConfig::max_attempts_3(),
        )
        .await,
    );
    let faults = KeyValueStorageFaults::default();
    let service = DefaultWorkerService::new(
        Arc::new(FaultInjectingKeyValueStorage::new(
            Arc::new(InMemoryKeyValueStorage::new()),
            faults.clone(),
        )),
        Arc::new(ShardServiceDefault::new()),
        oplog_service.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let consumer = owned_agent("unread-consumer");
    let source = owned_agent("unread-source");
    let oplog = create_oplog(oplog_service.as_ref(), &consumer).await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let invocation = session_key(&consumer, &test_invocation_id("consume".into()));
    let attachment = StreamAttachmentKey {
        attachment_id: AttachmentId::primary(
            consumer.environment_id,
            &consumer.agent_id,
            &invocation.idempotency_key,
        )
        .unwrap(),
        stream_id: StreamId(uuid::Uuid::new_v4()),
        epoch: 1,
        session_key: invocation.clone(),
        producer_environment_id: source.environment_id,
        producer: source.agent_id,
        expected_producer_fingerprint: AgentFingerprint::new(),
        consumer_environment_id: consumer.environment_id,
        consumer: consumer.agent_id,
        expected_consumer_fingerprint: invocation.callee_fingerprint,
        consumer_invocation: invocation.clone(),
    };
    let probe = DbDirectStreamAttachmentConsumerProbe::new(Arc::new(service), oplog_service);

    let assert_unavailable = |status: Result<ConsumerAttachmentStatus, StreamStoreError>| {
        let error = status.unwrap_err();
        assert!(
            matches!(&error, StreamStoreError::Unreadable(unreadable)
                if unreadable.agent_id == consumer.agent_id
                    && unreadable.to_string().contains("read timed out")),
            "{error:?}"
        );
        assert_eq!(
            DurableStreamRemoteError::from_producer(error, WorkerExecutorError::runtime),
            DurableStreamRemoteError::Unavailable
        );
    };
    let assert_refused = |status: Result<ConsumerAttachmentStatus, StreamStoreError>| {
        let error = DurableStreamRemoteError::from_producer(
            status.unwrap_err(),
            WorkerExecutorError::runtime,
        );
        assert!(
            matches!(
                &error,
                DurableStreamRemoteError::Other(WorkerExecutorError::Runtime { details })
                    if details.contains("permission denied")
            ),
            "{error:?}"
        );
    };

    indexed.set_read_error(Some(IndexedStorageError::Transient(
        "read timed out".into(),
    )));
    assert_unavailable(probe.status(&attachment).await);
    indexed.set_read_error(Some(IndexedStorageError::Other("permission denied".into())));
    assert_refused(probe.status(&attachment).await);
    indexed.set_read_error(None);

    faults.fail_session_index(
        &consumer,
        KeyValueStorageError::Transient("read timed out".into()),
    );
    assert_unavailable(probe.status(&attachment).await);
    faults.clear();
    faults.fail_session_index(
        &consumer,
        KeyValueStorageError::Other("permission denied".into()),
    );
    assert_refused(probe.status(&attachment).await);
    faults.clear();

    assert_eq!(
        probe.status(&attachment).await,
        Ok(ConsumerAttachmentStatus::Missing),
        "the consumer has no such session"
    );
}

/// The consumer probe reads the journal of the consumer from the retained start. The record of
/// the reader and its source-unavailable overlay are after the start, and an entry before the
/// start is gone from the retained oplog.
#[test]
#[test_r::timeout("30s")]
async fn the_consumer_probe_reads_the_journal_from_the_retained_start() {
    use crate::durable_host::durable_stream::{
        DbDirectStreamAttachmentConsumerProbe, StreamAttachmentConsumerProbe,
    };
    use crate::services::oplog::retention::RetentionOplogService;
    use crate::services::oplog::retention::test_oplog::store_retention_fixture;
    use golem_common::model::durable_stream::*;
    use golem_schema::schema::SchemaFingerprintV1;

    let kv = Arc::new(InMemoryKeyValueStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            Arc::new(InMemoryIndexedStorage::new()),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let oplog_service: Arc<dyn OplogService> =
        Arc::new(RetentionOplogService::new(primary, kv.clone()));
    let service = Arc::new(DefaultWorkerService::new(
        kv.clone(),
        Arc::new(ShardServiceDefault::new()),
        oplog_service.clone(),
        Arc::new(super::tests::IndexTestComponentService),
        Arc::new(GolemConfig::default()),
    ));
    let consumer = owned_agent("retained-consumer");
    let source = owned_agent("retained-source");
    let invocation = session_key(&consumer, &test_invocation_id("consume".into()));
    let oplog = create_oplog_with_identity(
        oplog_service.as_ref(),
        &consumer,
        AgentMode::Durable,
        invocation.callee_fingerprint,
    )
    .await;
    append_memory_hint(oplog.as_ref()).await;
    let handle = DurableStreamHandle {
        format_version: 1,
        stream_id: StreamId(uuid::Uuid::new_v4()),
        producer_environment_id: source.environment_id,
        producer: source.agent_id,
        expected_producer_fingerprint: AgentFingerprint::new(),
        producer_generation: OplogIndex::NONE,
        source_invocation: session_key(&source, &test_invocation_id("produce".into())),
        component_revision: ComponentRevision::INITIAL,
        element_schema_fingerprint: SchemaFingerprintV1([0; 32]),
    };
    let retained_start = append_session(
        oplog.as_ref(),
        StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
            format_version: 1,
            session_key: local_registration(&invocation),
            mapping: StreamBindingRecord {
                transport_stream_id: 0,
                source: StreamRecordReference::Foreign(handle.clone()),
                role: SessionStreamRole::Input,
            },
        }),
    )
    .await;
    assert!(retained_start > OplogIndex::from_u64(2));
    let reader_id = local_reader(retained_start, 0);
    let offset = StreamOffset::new(OplogIndex::from_u64(79), 0);
    append_session(
        oplog.as_ref(),
        StreamSessionRecord::SourceUnavailable(StreamSourceUnavailableRecord {
            format_version: 1,
            session_key: local_registration(&invocation),
            reader_id,
            source_offset: offset,
            consumer_read_ordinal: 0,
        }),
    )
    .await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let horizon = oplog.current_oplog_index().await;
    drop(oplog);
    store_retention_fixture(
        kv.as_ref(),
        &consumer,
        AgentMode::Durable,
        invocation.callee_fingerprint,
        retained_start,
    )
    .await;
    service
        .write_cached_status(
            &consumer,
            invocation.callee_fingerprint,
            None,
            AgentStatusRecord {
                oplog_idx: horizon,
                agent_mode: AgentMode::Durable,
                has_durable_stream_history: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let attachment = StreamAttachmentKey {
        attachment_id: AttachmentId::primary(
            consumer.environment_id,
            &consumer.agent_id,
            &invocation.idempotency_key,
        )
        .unwrap(),
        stream_id: handle.stream_id,
        epoch: 1,
        session_key: invocation.clone(),
        producer_environment_id: source.environment_id,
        producer: source.agent_id,
        expected_producer_fingerprint: handle.expected_producer_fingerprint,
        consumer_environment_id: consumer.environment_id,
        consumer: consumer.agent_id,
        expected_consumer_fingerprint: invocation.callee_fingerprint,
        consumer_invocation: invocation.clone(),
    };
    let probe = DbDirectStreamAttachmentConsumerProbe::new(service, oplog_service);

    let inspection = probe
        .journal_inspection(&attachment)
        .await
        .unwrap()
        .expect("the reader of the attachment is after the start");
    assert_eq!(inspection.len(), 1);
    assert_eq!(inspection[0].reader_id, reader_id);
    assert_eq!(inspection[0].source_unavailable, Some(offset));
}

/// The consumer probe refuses a reader that a record below the retained start introduced: the
/// first records of its journal are gone, so the reader is expired with the start, not a gap
/// or an unknown reader.
#[test]
#[test_r::timeout("30s")]
async fn the_consumer_probe_refuses_a_reader_introduced_below_the_retained_start() {
    use crate::durable_host::durable_stream::{
        DbDirectStreamAttachmentConsumerProbe, StreamAttachmentConsumerProbe, StreamStoreError,
    };
    use crate::services::oplog::OplogReadError;
    use crate::services::oplog::retention::RetentionOplogService;
    use crate::services::oplog::retention::test_oplog::store_retention_fixture;
    use golem_common::model::durable_stream::*;
    use golem_schema::schema::SchemaFingerprintV1;

    let kv = Arc::new(InMemoryKeyValueStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            Arc::new(InMemoryIndexedStorage::new()),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let oplog_service: Arc<dyn OplogService> =
        Arc::new(RetentionOplogService::new(primary, kv.clone()));
    let service = Arc::new(DefaultWorkerService::new(
        kv.clone(),
        Arc::new(ShardServiceDefault::new()),
        oplog_service.clone(),
        Arc::new(super::tests::IndexTestComponentService),
        Arc::new(GolemConfig::default()),
    ));
    let consumer = owned_agent("expired-consumer");
    let source = owned_agent("expired-source");
    let invocation = session_key(&consumer, &test_invocation_id("consume".into()));
    let oplog = create_oplog_with_identity(
        oplog_service.as_ref(),
        &consumer,
        AgentMode::Durable,
        invocation.callee_fingerprint,
    )
    .await;
    append_memory_hint(oplog.as_ref()).await;
    let handle = DurableStreamHandle {
        format_version: 1,
        stream_id: StreamId(uuid::Uuid::new_v4()),
        producer_environment_id: source.environment_id,
        producer: source.agent_id,
        expected_producer_fingerprint: AgentFingerprint::new(),
        producer_generation: OplogIndex::NONE,
        source_invocation: session_key(&source, &test_invocation_id("produce".into())),
        component_revision: ComponentRevision::INITIAL,
        element_schema_fingerprint: SchemaFingerprintV1([0; 32]),
    };
    let introducing = append_session(
        oplog.as_ref(),
        StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
            format_version: 1,
            session_key: local_registration(&invocation),
            mapping: StreamBindingRecord {
                transport_stream_id: 0,
                source: StreamRecordReference::Foreign(handle.clone()),
                role: SessionStreamRole::Input,
            },
        }),
    )
    .await;
    let reader_id = local_reader(introducing, 0);
    let offset = StreamOffset::new(OplogIndex::from_u64(79), 0);
    let retained_start = append_session(
        oplog.as_ref(),
        StreamSessionRecord::SourceUnavailable(StreamSourceUnavailableRecord {
            format_version: 1,
            session_key: local_registration(&invocation),
            reader_id,
            source_offset: offset,
            consumer_read_ordinal: 0,
        }),
    )
    .await;
    assert_eq!(retained_start, introducing.next());
    oplog.commit(CommitLevel::Always).await.unwrap();
    let horizon = oplog.current_oplog_index().await;
    drop(oplog);
    service
        .write_cached_status(
            &consumer,
            invocation.callee_fingerprint,
            None,
            AgentStatusRecord {
                oplog_idx: horizon,
                agent_mode: AgentMode::Durable,
                has_durable_stream_history: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let attachment = StreamAttachmentKey {
        attachment_id: AttachmentId::primary(
            consumer.environment_id,
            &consumer.agent_id,
            &invocation.idempotency_key,
        )
        .unwrap(),
        stream_id: handle.stream_id,
        epoch: 1,
        session_key: invocation.clone(),
        producer_environment_id: source.environment_id,
        producer: source.agent_id,
        expected_producer_fingerprint: handle.expected_producer_fingerprint,
        consumer_environment_id: consumer.environment_id,
        consumer: consumer.agent_id,
        expected_consumer_fingerprint: invocation.callee_fingerprint,
        consumer_invocation: invocation.clone(),
    };
    let probe = DbDirectStreamAttachmentConsumerProbe::new(service, oplog_service);
    let full = probe
        .journal_inspection(&attachment)
        .await
        .unwrap()
        .expect("the full oplog holds the reader");
    assert_eq!(full.len(), 1);
    assert_eq!(full[0].reader_id, reader_id);

    store_retention_fixture(
        kv.as_ref(),
        &consumer,
        AgentMode::Durable,
        invocation.callee_fingerprint,
        retained_start,
    )
    .await;
    let expired = probe.journal_inspection(&attachment).await;
    assert!(
        matches!(
            &expired,
            Err(StreamStoreError::Unreadable(unreadable))
                if unreadable.error == OplogReadError::Expired { retained_start }
        ),
        "{expired:?}"
    );
}

/// An oplog of `owner` with memory hints from index 2 to 4 behind the retention layer at start 3,
/// and a worker service whose stream session index covers none of it, so that a walk after the
/// indexed coverage reads the whole oplog.
async fn hinted_oplog_from_start_3(owner: &OwnedAgentId) -> (DefaultWorkerService, Arc<dyn Oplog>) {
    use crate::services::oplog::retention::test_oplog::{at, retained_handle};

    let (service, _) = service().await;
    let (_, _, primary) = service_with_oplog().await;
    let oplog = create_oplog(primary.as_ref(), owner).await;
    append_memory_hint(oplog.as_ref()).await;
    append_memory_hint(oplog.as_ref()).await;
    assert_eq!(
        append_memory_hint(oplog.as_ref()).await,
        OplogIndex::from_u64(4)
    );
    oplog.commit(CommitLevel::Always).await.unwrap();
    let retained = retained_handle(oplog, owner.agent_id, at(3));
    (service, retained)
}

/// The recovery cache of the stream topology walks the oplog after its indexed coverage from
/// the retained start, not from index 1.
#[test]
async fn the_topology_recovery_walk_reads_from_the_retained_start() {
    let owner = owned_agent("recovery-walk");
    let (service, retained) = hinted_oplog_from_start_3(&owner).await;
    let mut cache = crate::worker::DurableTopologyRecoveryCache::default();
    assert_eq!(
        cache
            .refresh_through(
                OplogIndex::from_u64(4),
                retained.as_ref(),
                &service,
                &owner,
                AgentMode::Durable,
                test_fingerprint(),
            )
            .await,
        Ok(())
    );
}

/// The fold of a stream session suffix reads the oplog after the indexed coverage from the
/// retained start, not from index 1.
#[test]
async fn the_stream_session_suffix_fold_reads_from_the_retained_start() {
    let owner = owned_agent("suffix-fold");
    let (service, retained) = hinted_oplog_from_start_3(&owner).await;
    let session = session_key(&owner, &test_invocation_id("suffix".into()));
    let folded = crate::worker::fold_stream_session_suffix(
        retained.as_ref(),
        &service,
        &owner,
        AgentMode::Durable,
        test_fingerprint(),
        &session,
        None,
    )
    .await;
    let (metadata, resume_offset) = folded.expect("the fold reads only retained entries");
    assert_eq!(metadata.covered_through(), OplogIndex::from_u64(4));
    assert_eq!(resume_offset, None);
}

/// The fold of a stream session suffix gives the index of the first resume attempt of the
/// session with the requested attempt id, and no index for a resume attempt with another id.
#[test]
async fn the_stream_session_suffix_fold_finds_the_resume_attempt_of_its_attempt() {
    let owner = owned_agent("suffix-resume");
    let (service, _) = service().await;
    let (_, _, primary) = service_with_oplog().await;
    let oplog = create_oplog(primary.as_ref(), &owner).await;
    let key = test_invocation_id("suffix-resume".into());
    let session = session_key(&owner, &key);
    let attempt_id = AttemptId::fresh();
    let resume = append_session(
        oplog.as_ref(),
        StreamSessionRecord::ResumeAttempt(StreamSessionResumeAttemptRecord {
            format_version: 1,
            session_key: key,
            attempt: ResumeAttemptDescriptor {
                format_version: 1,
                operation: StreamResumeOperation::Takeover,
                session_key: session.clone(),
                attachment_id: AttachmentId::primary(owner.environment_id, &owner.agent_id, &key)
                    .unwrap(),
                expected_callee_fingerprint: session.callee_fingerprint,
                attempt_id,
                expected_epoch: 1,
                effective_identity: vec![],
                cursors: vec![],
                live_join_buffer_events: 1,
            },
            accepted_epoch: 2,
        }),
    )
    .await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let resume_offset = |attempt| {
        let oplog = oplog.clone();
        let service = &service;
        let owner = &owner;
        let session = &session;
        async move {
            crate::worker::fold_stream_session_suffix(
                oplog.as_ref(),
                service,
                owner,
                AgentMode::Durable,
                test_fingerprint(),
                session,
                Some(attempt),
            )
            .await
            .expect("the fold reads the oplog")
            .1
        }
    };
    assert_eq!(resume_offset(attempt_id).await, Some(resume));
    assert_eq!(resume_offset(AttemptId::fresh()).await, None);
}

/// A fork marker after the indexed coverage makes the fold of a stream session suffix read the
/// index again. The fold fails while the index does not cover the marker, and goes on when the
/// index covers it.
#[test]
#[test_r::timeout("30s")]
async fn the_stream_session_suffix_fold_needs_the_fork_marker_in_the_index() {
    use golem_common::model::regions::OplogRegion;

    let oplog_service = Arc::new(
        PrimaryOplogService::new(
            Arc::new(InMemoryIndexedStorage::new()),
            Arc::new(InMemoryBlobStorage::new()),
            1000,
            1000,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let service = DefaultWorkerService::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        Arc::new(ShardServiceDefault::new()),
        oplog_service.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let owner = owned_agent("suffix-cut");
    let key = test_invocation_id("suffix-cut".into());
    let session = session_key(&owner, &key);
    let oplog = create_oplog(oplog_service.as_ref(), &owner).await;
    append_session(oplog.as_ref(), prepared_record(&owner, &key)).await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let region = OplogRegion {
        start: OplogIndex::INITIAL.next(),
        end: oplog.current_oplog_index().await,
    };
    let marker = DurableStreamOplogRecord::Session(
        None,
        Box::new(StreamSessionRecord::ForkCut(StreamForkCutRecord {
            format_version: 1,
            request_hash: vec![0; 32],
            creation_fingerprint: session.callee_fingerprint,
            export: None,
            cut_index: OplogIndex::INITIAL,
            revert: Some(region.clone()),
            epoch_floor: 2,
            selected_stream_id: None,
            retained_through: None,
        })),
    )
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
    let marker = oplog.current_oplog_index().await;
    let fold = || {
        crate::worker::fold_stream_session_suffix(
            oplog.as_ref(),
            &service,
            &owner,
            AgentMode::Durable,
            session.callee_fingerprint,
            &session,
            None,
        )
    };
    assert!(
        matches!(
            fold().await,
            Err(WorkerExecutorError::Runtime { details }) if details.contains("fork marker")
        ),
        "an uncommitted marker fails the fold"
    );
    oplog.commit(CommitLevel::Always).await.unwrap();
    let (metadata, _) = fold().await.expect("the index covers the marker");
    assert_eq!(metadata.covered_through(), marker);
}

/// A worker service whose stream session index gives control metadata covered through the next
/// index of its script at each lookup. It has no other service.
struct ScriptedCoverage(std::sync::Mutex<std::collections::VecDeque<OplogIndex>>);

#[async_trait]
impl WorkerService for ScriptedCoverage {
    fn cancellation_recovery_index(&self) -> Arc<recovery_index::RecoveryIndex> {
        unimplemented!()
    }

    async fn protect_awaited_rpc_history(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: AgentFingerprint,
    ) -> Result<(), WorkerExecutorError> {
        unimplemented!()
    }

    async fn lookup_durable_stream_control_metadata(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: AgentFingerprint,
        _key: &golem_common::base_model::durable_stream::StreamSessionKey,
    ) -> Result<
        crate::durable_host::durable_stream::SessionControlMetadata,
        crate::durable_host::durable_stream::SessionError,
    > {
        let mut metadata = crate::durable_host::durable_stream::SessionControlMetadata::default();
        metadata.advance_coverage(
            self.0
                .lock()
                .unwrap()
                .pop_front()
                .expect("a scripted lookup"),
        );
        Ok(metadata)
    }

    async fn get(
        &self,
        _owned_agent_id: &OwnedAgentId,
    ) -> Result<Option<GetWorkerMetadataResult>, WorkerExecutorError> {
        unimplemented!()
    }

    async fn lookup_durable_stream_session(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: AgentFingerprint,
        _status: &golem_common::model::AgentStatusRecord,
        _key: &InvocationId,
    ) -> Result<
        Option<golem_common::model::DurableStreamSessionStatus>,
        crate::durable_host::durable_stream::SessionError,
    > {
        unimplemented!()
    }

    async fn get_running_workers_in_shards(
        &self,
        _on_stale: crate::services::worker::OnStale<'_>,
    ) -> Result<Vec<GetWorkerMetadataResult>, WorkerExecutorError> {
        unimplemented!()
    }

    async fn remove(
        &self,
        _lifecycle: &mut crate::services::oplog::OplogLifecycleGuard,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: AgentFingerprint,
        _expected_epoch: Option<golem_common::model::ShardEpoch>,
        _after_oplog_delete: &(dyn Fn(AgentFingerprint) + Send + Sync),
    ) -> Result<(), WorkerExecutorError> {
        unimplemented!()
    }

    async fn run_excluding_removal<'a>(
        &self,
        _agent_id: &golem_common::model::AgentId,
        _operation: futures::future::BoxFuture<'a, Result<bool, WorkerExecutorError>>,
    ) -> Result<bool, WorkerExecutorError> {
        unimplemented!()
    }

    async fn remove_cached_status(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _fingerprint: AgentFingerprint,
    ) -> Result<(), WorkerExecutorError> {
        unimplemented!()
    }

    async fn resolve_agent_identity(
        &self,
        _owned_agent_id: &OwnedAgentId,
    ) -> Result<Option<crate::services::worker::ResolvedAgentIdentity>, WorkerExecutorError> {
        unimplemented!()
    }

    async fn write_cached_status(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _fingerprint: AgentFingerprint,
        _previous_status: Option<&golem_common::model::AgentStatusRecord>,
        _status_value: golem_common::model::AgentStatusRecord,
    ) -> Result<golem_common::model::AgentStatusRecord, WorkerExecutorError> {
        unimplemented!()
    }

    async fn read_cached_status(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _fingerprint: AgentFingerprint,
        _agent_mode: AgentMode,
    ) -> Result<Option<golem_common::model::AgentStatusRecord>, WorkerExecutorError> {
        unimplemented!()
    }

    async fn read_status_checkpoint(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _fingerprint: AgentFingerprint,
        _agent_mode: AgentMode,
    ) -> Result<Option<golem_common::model::AgentStatusRecord>, WorkerExecutorError> {
        unimplemented!()
    }

    async fn write_status_checkpoint(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _fingerprint: AgentFingerprint,
        _previous_checkpoint: Option<&golem_common::model::AgentStatusRecord>,
        _checkpoint: golem_common::model::AgentStatusRecord,
    ) -> Result<golem_common::model::AgentStatusRecord, WorkerExecutorError> {
        unimplemented!()
    }

    async fn set_assignment_tracking(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _fingerprint: AgentFingerprint,
        _status_value: &golem_common::model::AgentStatusRecord,
    ) -> Result<(), String> {
        unimplemented!()
    }

    async fn track_for_assignment_recovery(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _fingerprint: AgentFingerprint,
    ) -> Result<(), String> {
        unimplemented!()
    }

    async fn remove_if_stale(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _fingerprint: AgentFingerprint,
        _on_stale: crate::services::worker::OnStale<'_>,
    ) -> Result<bool, WorkerExecutorError> {
        unimplemented!()
    }
}

/// At a fork marker after the indexed coverage, the fold of a stream session suffix reads the
/// index again. When the index then covers the oplog through the marker, or through a later
/// index, the fold goes on after the coverage of the index.
#[test]
async fn the_stream_session_suffix_fold_goes_on_when_the_index_covers_the_fork_marker() {
    let owner = owned_agent("suffix-cut-covered");
    let key = test_invocation_id("suffix-cut-covered".into());
    let session = session_key(&owner, &key);
    let (_, _, primary) = service_with_oplog().await;
    let oplog = create_oplog(primary.as_ref(), &owner).await;
    let marker = append_session(
        oplog.as_ref(),
        StreamSessionRecord::ForkCut(StreamForkCutRecord {
            format_version: 1,
            request_hash: vec![0; 32],
            creation_fingerprint: session.callee_fingerprint,
            export: None,
            cut_index: OplogIndex::INITIAL,
            revert: None,
            epoch_floor: 2,
            selected_stream_id: None,
            retained_through: None,
        }),
    )
    .await;
    let last = append_memory_hint(oplog.as_ref()).await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let folds = futures::future::join_all([marker, last].map(|covered| {
        let oplog = oplog.clone();
        let owner = &owner;
        let session = &session;
        async move {
            let service =
                ScriptedCoverage(std::sync::Mutex::new([OplogIndex::INITIAL, covered].into()));
            let folded = crate::worker::fold_stream_session_suffix(
                oplog.as_ref(),
                &service,
                owner,
                AgentMode::Durable,
                session.callee_fingerprint,
                session,
                None,
            )
            .await
            .map(|(metadata, resume_offset)| (metadata.covered_through(), resume_offset))
            .map_err(|error| error.to_string());
            let lookups_left = service.0.lock().unwrap().len();
            (folded, lookups_left)
        }
    }))
    .await;
    assert_eq!(folds, vec![(Ok((last, None)), 0), (Ok((last, None)), 0)]);
}

async fn service() -> (DefaultWorkerService, Arc<InMemoryKeyValueStorage>) {
    let kv = Arc::new(InMemoryKeyValueStorage::new());
    let oplog = Arc::new(
        PrimaryOplogService::new(
            Arc::new(InMemoryIndexedStorage::new()),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    (
        DefaultWorkerService::new(
            kv.clone(),
            Arc::new(ShardServiceDefault::new()),
            oplog,
            Arc::new(UnusedComponentService),
            Arc::new(GolemConfig::default()),
        ),
        kv,
    )
}

async fn service_with_oplog() -> (
    DefaultWorkerService,
    Arc<InMemoryKeyValueStorage>,
    Arc<PrimaryOplogService>,
) {
    let kv = Arc::new(InMemoryKeyValueStorage::new());
    let oplog = Arc::new(
        PrimaryOplogService::new(
            Arc::new(InMemoryIndexedStorage::new()),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let service = DefaultWorkerService::new(
        kv.clone(),
        Arc::new(ShardServiceDefault::new()),
        oplog.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    (service, kv, oplog)
}

fn independent_stream_index(
    kv: Arc<dyn KeyValueStorage + Send + Sync>,
    oplog: &Arc<PrimaryOplogService>,
) -> StreamSessionIndexService {
    let oplog: Arc<dyn OplogService> = oplog.clone();
    StreamSessionIndexService::new(kv, Arc::downgrade(&oplog))
}

fn session_key(id: &OwnedAgentId, key: &InvocationId) -> StreamInvocationId {
    StreamInvocationId {
        callee_environment_id: id.environment_id,
        callee: id.agent_id,
        callee_fingerprint: test_fingerprint(),
        idempotency_key: *key,
    }
}

fn prepared_record(id: &OwnedAgentId, key: &InvocationId) -> StreamSessionRecord {
    let session_key = session_key(id, key);
    StreamSessionRecord::Prepared(StreamSessionPreparedRecord {
        format_version: 1,
        public_session_id: key.to_string(),
        route_scope: Some(test_route_scope()),
        session_key: *key,
        expiry_policy: StreamSessionExpiryPolicy::None,
        expiry_deadline_millis: None,
        attempt: StartAttemptDescriptor {
            format_version: 1,
            session_key: session_key.clone(),
            attachment_id: AttachmentId::primary(id.environment_id, &id.agent_id, key).unwrap(),
            expected_callee_fingerprint: session_key.callee_fingerprint,
            attempt_id: AttemptId(uuid::Uuid::new_v4()),
            invocation: PersistedStreamInvocationDescriptor {
                format_version: 1,
                session_key,
                target_component_revision: ComponentRevision::INITIAL,
                target: golem_common::base_model::durable_stream::PersistedInvocationTarget::AgentMethod {
                    method_name: "test".into(),
                },
                invocation_value: vec![],
                stream_handles: vec![],
                execution_config: vec![],
                effective_identity: vec![],
            },
            effective_identity: vec![],
            live_join_buffer_events: 1,
        },
        stream_mappings: vec![],
    })
}

fn prepared_with_reader(id: &OwnedAgentId, key: &InvocationId) -> StreamSessionRecord {
    let StreamSessionRecord::Prepared(mut record) = prepared_record(id, key) else {
        unreachable!()
    };
    let mut source = id.clone();
    source.agent_id = crate::test_agent_id("remote-reader-source");
    let source_session = session_key(&source, key);
    let handle = golem_common::model::durable_stream::DurableStreamHandle {
        format_version: 1,
        stream_id: golem_common::model::durable_stream::StreamId(uuid::Uuid::from_u128(1234)),
        producer_environment_id: source.environment_id,
        producer: source.agent_id,
        expected_producer_fingerprint: source_session.callee_fingerprint,
        producer_generation: OplogIndex::NONE,
        source_invocation: source_session,
        component_revision: ComponentRevision::INITIAL,
        element_schema_fingerprint: golem_schema::schema::SchemaFingerprintV1([0; 32]),
    };
    record
        .attempt
        .invocation
        .stream_handles
        .push(handle.clone());
    record.stream_mappings.push(
        golem_common::model::durable_stream::StreamBindingRecord::foreign(
            &golem_common::model::durable_stream::StreamSessionMappingRecord {
                transport_stream_id: 0,
                handle,
                role: golem_common::model::durable_stream::SessionStreamRole::Input,
            },
        ),
    );
    StreamSessionRecord::Prepared(record)
}

fn agent_metadata(id: &OwnedAgentId) -> AgentMetadata {
    agent_metadata_with_fingerprint(id, test_fingerprint())
}

fn agent_metadata_with_fingerprint(
    id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
) -> AgentMetadata {
    agent_metadata_with_identity(id, AgentMode::Durable, fingerprint)
}

fn agent_metadata_with_identity(
    id: &OwnedAgentId,
    agent_mode: AgentMode,
    fingerprint: AgentFingerprint,
) -> AgentMetadata {
    AgentMetadata {
        standalone_tool: None,
        agent_id: id.agent_id,
        component_id: Some(golem_common::model::component::ComponentId(
            uuid::Uuid::nil(),
        )),
        agent_type_name: None,
        canonical_key: None,
        owner_kind: golem_common::model::agent::OwnerKind::ComponentAgent,
        env: vec![],
        environment_id: id.environment_id,
        created_by: AccountId::new(),
        created_by_email: AccountEmail::new("session-index@test"),
        config: vec![],
        created_at: Timestamp::now_utc(),
        parent: None,
        last_known_status: AgentStatusRecord::default(),
        constructor_parameters: None,
        fingerprint,
        agent_mode,
        create_request: golem_common::model::oplog::CreateRequest::new(
            golem_common::model::oplog::CreateRequestKind::GetOrCreate,
            None,
            golem_common::model::caller::Caller::anonymous(),
            &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
        ),
    }
}

fn stale_status() -> read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord> {
    read_only_lock::arc_swap::ReadOnlyView::new(Arc::new(arc_swap::ArcSwap::from_pointee(
        AgentStatusRecord::default(),
    )))
}

fn suspended_status() -> read_only_lock::std::ReadOnlyLock<ExecutionStatus> {
    read_only_lock::std::ReadOnlyLock::new(Arc::new(RwLock::new(ExecutionStatus::Suspended {
        agent_mode: AgentMode::Durable,
        timestamp: Timestamp::now_utc(),
    })))
}

async fn create_oplog(service: &dyn OplogService, id: &OwnedAgentId) -> Arc<dyn Oplog> {
    create_oplog_with_fingerprint(service, id, test_fingerprint()).await
}

async fn create_oplog_with_fingerprint(
    service: &dyn OplogService,
    id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
) -> Arc<dyn Oplog> {
    create_oplog_with_identity(service, id, AgentMode::Durable, fingerprint).await
}

async fn create_oplog_with_identity(
    service: &dyn OplogService,
    id: &OwnedAgentId,
    mode: AgentMode,
    fingerprint: AgentFingerprint,
) -> Arc<dyn Oplog> {
    let metadata = agent_metadata_with_identity(id, mode, fingerprint);
    service
        .create_fresh(
            &mut service.lock_lifecycle(&id.agent_id).await,
            id,
            mode,
            create_entry(id, mode, metadata.created_by, metadata.fingerprint),
            metadata,
            stale_status(),
            suspended_status(),
            None,
        )
        .await
        .unwrap()
}

async fn append_session(oplog: &dyn Oplog, record: StreamSessionRecord) -> OplogIndex {
    oplog
        .add(DurableStreamOplogRecord::Session(None, Box::new(record)).into_inline_entry())
        .await
        .expect("oplog write")
}

fn returned_entry(invocation_id: InvocationId, value: Vec<u8>) -> OplogEntry {
    OplogEntry::agent_invocation_returned(
        invocation_id,
        OplogPayload::Inline(Box::new(golem_common::model::oplog::ReturnedValue {
            value,
            stream_bindings: vec![],
        })),
        None,
        ComponentRevision::INITIAL,
    )
}

async fn append_accepted_session(oplog: &dyn Oplog, record: StreamSessionRecord) -> OplogIndex {
    let StreamSessionRecord::Prepared(prepared) = &record else {
        panic!("expected Prepared record")
    };
    let pending = append_pending_invocation(oplog, &prepared.session_key).await;
    append_session(
        oplog,
        StreamSessionRecord::Attached(StreamSessionAttachedRecord {
            format_version: 1,
            session_key: prepared.session_key,
            acceptance: prepared.acceptance(),
            attachment_id: prepared.attempt.attachment_id,
            attempt_id: prepared.attempt.attempt_id,
            epoch: 1,
            pending_invocation_oplog_index: pending,
        }),
    )
    .await;
    append_session(oplog, record).await
}

async fn append_memory_hint(oplog: &dyn Oplog) -> OplogIndex {
    oplog
        .add(OplogEntry::grow_memory(0))
        .await
        .expect("oplog write")
}

#[test]
async fn retained_evidence_rejects_uncommitted_reverted_and_wrong_incarnation_entries() {
    use crate::worker::status::read_retained_oplog_evidence;
    use golem_common::model::regions::OplogRegion;

    let (service, _, oplog_service) = service_with_oplog().await;
    let owner = owned_agent("proof-source");
    let fingerprint = test_fingerprint();
    let oplog = create_oplog(oplog_service.as_ref(), &owner).await;
    let retained = append_memory_hint(oplog.as_ref()).await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let dropped = append_memory_hint(oplog.as_ref()).await;
    assert_eq!(
        oplog_service
            .try_get_last_index(&owner, AgentMode::Durable)
            .await
            .unwrap(),
        retained
    );
    assert!(
        read_retained_oplog_evidence(&service, &owner, fingerprint, &[dropped])
            .await
            .unwrap()
            .is_none()
    );
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert!(
        read_retained_oplog_evidence(&service, &owner, fingerprint, &[retained, dropped])
            .await
            .unwrap()
            .is_some_and(|evidence| evidence.len() == 2)
    );

    oplog
        .add(OplogEntry::revert(
            OplogRegion {
                start: dropped,
                end: dropped,
            },
            golem_common::model::component::ComponentRevision::INITIAL,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ))
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert!(
        read_retained_oplog_evidence(&service, &owner, fingerprint, &[dropped])
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        read_retained_oplog_evidence(&service, &owner, fingerprint, &[retained])
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        read_retained_oplog_evidence(
            &service,
            &owner,
            AgentFingerprint(uuid::Uuid::new_v4()),
            &[retained]
        )
        .await
        .unwrap()
        .is_none()
    );
}

#[test]
async fn retained_evidence_rejects_expired_entries_but_reads_the_retained_suffix() {
    use crate::services::oplog::retention::{RetentionOplogService, advance_oplog_retention};
    use crate::worker::status::read_retained_oplog_evidence;
    use golem_common::model::regions::OplogRegion;

    let (_, kv, primary) = service_with_oplog().await;
    let oplog_service: Arc<dyn OplogService> =
        Arc::new(RetentionOplogService::new(primary, kv.clone()));
    let service = DefaultWorkerService::new(
        kv.clone(),
        Arc::new(ShardServiceDefault::new()),
        oplog_service.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let mode = AgentMode::Durable;
    let fingerprint = test_fingerprint();
    let owner = owned_agent("retained-proof-source");
    let oplog = create_oplog(oplog_service.as_ref(), &owner).await;
    let retained = append_memory_hint(oplog.as_ref()).await;
    let dropped = append_memory_hint(oplog.as_ref()).await;
    oplog
        .add(OplogEntry::revert(
            OplogRegion {
                start: dropped,
                end: dropped,
            },
            golem_common::model::component::ComponentRevision::INITIAL,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ))
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    advance_oplog_retention(kv.as_ref(), oplog_service.as_ref(), &owner, mode, retained)
        .await
        .unwrap();

    let evidence = read_retained_oplog_evidence(&service, &owner, fingerprint, &[retained])
        .await
        .unwrap()
        .expect("the selected entry and its later revert markers are retained");
    assert!(matches!(
        evidence.get(&retained),
        Some(OplogEntry::GrowMemory { .. })
    ));
    for index in [OplogIndex::INITIAL, dropped] {
        assert!(
            read_retained_oplog_evidence(&service, &owner, fingerprint, &[index])
                .await
                .unwrap()
                .is_none()
        );
    }

    let create_only = owned_agent("expired-proof-create");
    let _oplog = create_oplog(oplog_service.as_ref(), &create_only).await;
    advance_oplog_retention(
        kv.as_ref(),
        oplog_service.as_ref(),
        &create_only,
        mode,
        OplogIndex::INITIAL.next(),
    )
    .await
    .unwrap();
    assert!(
        read_retained_oplog_evidence(&service, &create_only, fingerprint, &[OplogIndex::INITIAL])
            .await
            .unwrap()
            .is_none(),
        "a readable Create below the boundary is identity, not retained evidence"
    );
}

#[test]
#[test_r::timeout("30s")]
async fn retained_evidence_rejects_retention_advance_during_region_scan() {
    use crate::services::oplog::retention::{RetentionOplogService, advance_oplog_retention};
    use crate::services::oplog::tests::ReadCountingIndexedStorage;
    use crate::worker::status::{StatusError, read_retained_oplog_evidence};

    for pause_at in [1, 1025] {
        let storage = Arc::new(ReadCountingIndexedStorage::new());
        let kv = Arc::new(InMemoryKeyValueStorage::new());
        let primary = Arc::new(
            PrimaryOplogService::new(
                storage.clone(),
                Arc::new(InMemoryBlobStorage::new()),
                10000,
                10000,
                100,
                32,
                RetryConfig::default(),
            )
            .await,
        );
        let oplog_service: Arc<dyn OplogService> =
            Arc::new(RetentionOplogService::new(primary, kv.clone()));
        let service = DefaultWorkerService::new(
            kv.clone(),
            Arc::new(ShardServiceDefault::new()),
            oplog_service.clone(),
            Arc::new(UnusedComponentService),
            Arc::new(GolemConfig::default()),
        );
        let owner = owned_agent("retention-race-proof");
        let oplog = create_oplog(oplog_service.as_ref(), &owner).await;
        for _ in 0..1025 {
            append_memory_hint(oplog.as_ref()).await;
        }
        oplog.commit(CommitLevel::Always).await.unwrap();
        let (reached, release) = storage.pause_read_at(pause_at);
        let read_owner = owner.clone();
        let reader = tokio::spawn(async move {
            read_retained_oplog_evidence(
                &service,
                &read_owner,
                test_fingerprint(),
                &[OplogIndex::INITIAL],
            )
            .await
        });
        reached.await.unwrap();
        advance_oplog_retention(
            kv.as_ref(),
            oplog_service.as_ref(),
            &owner,
            AgentMode::Durable,
            OplogIndex::INITIAL.next(),
        )
        .await
        .unwrap();
        release.send(()).unwrap();
        match reader.await.unwrap() {
            Ok(None) => {}
            Err(StatusError::Unreadable(error))
                if matches!(
                    error.error,
                    crate::services::oplog::OplogReadError::Expired { .. }
                ) => {}
            result => panic!("expired evidence after the read at {pause_at}: {result:?}"),
        }
    }
}

#[test]
#[test_r::timeout("30s")]
async fn retained_evidence_rejects_recreation_but_keeps_its_captured_horizon() {
    use crate::services::oplog::tests::ReadCountingIndexedStorage;
    use crate::worker::status::read_retained_oplog_evidence;
    use golem_common::model::regions::OplogRegion;

    for recreate in [false, true] {
        let storage = Arc::new(ReadCountingIndexedStorage::new());
        let primary = Arc::new(
            PrimaryOplogService::new(
                storage.clone(),
                Arc::new(InMemoryBlobStorage::new()),
                10000,
                10000,
                100,
                32,
                RetryConfig::default(),
            )
            .await,
        );
        let service = DefaultWorkerService::new(
            Arc::new(InMemoryKeyValueStorage::new()),
            Arc::new(ShardServiceDefault::new()),
            primary.clone(),
            Arc::new(UnusedComponentService),
            Arc::new(GolemConfig::default()),
        );
        let owner = owned_agent("concurrent-proof-source");
        let oplog = create_oplog(primary.as_ref(), &owner).await;
        let selected = append_memory_hint(oplog.as_ref()).await;
        for _ in 0..1024 {
            append_memory_hint(oplog.as_ref()).await;
        }
        oplog.commit(CommitLevel::Always).await.unwrap();
        // The region scan starts at the requested index; this pauses its second chunk.
        let (reached, release) = storage.pause_read_at(selected.as_u64() + 1024);
        let read_owner = owner.clone();
        let reader = tokio::spawn(async move {
            let evidence = read_retained_oplog_evidence(
                &service,
                &read_owner,
                test_fingerprint(),
                &[selected],
            )
            .await;
            (service, evidence)
        });
        reached.await.unwrap();
        if recreate {
            primary
                .delete(
                    &mut primary.lock_lifecycle(&owner.agent_id).await,
                    &owner,
                    AgentMode::Durable,
                    test_fingerprint(),
                    None,
                )
                .await
                .unwrap();
            drop(oplog);
            let replacement_service = PrimaryOplogService::new(
                storage.clone(),
                Arc::new(InMemoryBlobStorage::new()),
                10000,
                10000,
                100,
                32,
                RetryConfig::default(),
            )
            .await;
            let replacement = create_oplog_with_fingerprint(
                &replacement_service,
                &owner,
                AgentFingerprint(Uuid::new_v4()),
            )
            .await;
            assert_eq!(append_memory_hint(replacement.as_ref()).await, selected);
            replacement.commit(CommitLevel::Always).await.unwrap();
        } else {
            let tail = primary
                .try_get_last_index(&owner, AgentMode::Durable)
                .await
                .unwrap();
            oplog
                .add(OplogEntry::revert(
                    OplogRegion {
                        start: selected,
                        end: tail,
                    },
                    golem_common::model::component::ComponentRevision::INITIAL,
                    Box::new(golem_common::model::caller::Caller::anonymous()),
                ))
                .await
                .unwrap();
            oplog.commit(CommitLevel::Always).await.unwrap();
        }
        release.send(()).unwrap();
        let (service, evidence) = reader.await.unwrap();
        assert_eq!(evidence.unwrap().is_none(), recreate);
        assert!(
            read_retained_oplog_evidence(&service, &owner, test_fingerprint(), &[selected])
                .await
                .unwrap()
                .is_none()
        );
    }
}

/// A revert only drops entries before itself, so evidence at the tail of a long history is
/// checked against the history after it, not against the whole retained history.
#[test]
#[test_r::timeout("30s")]
async fn retained_evidence_reads_only_the_history_after_the_requested_index() {
    use crate::services::oplog::tests::ReadCountingIndexedStorage;
    use crate::worker::status::read_retained_oplog_evidence;

    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            10000,
            10000,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let service = DefaultWorkerService::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        Arc::new(ShardServiceDefault::new()),
        primary.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let owner = owned_agent("long-history-proof-source");
    let oplog = create_oplog(primary.as_ref(), &owner).await;
    let early = append_memory_hint(oplog.as_ref()).await;
    for _ in 0..4096 {
        append_memory_hint(oplog.as_ref()).await;
    }
    let late = append_memory_hint(oplog.as_ref()).await;
    oplog.commit(CommitLevel::Always).await.unwrap();

    let mut reads = Vec::new();
    for index in [early, late] {
        storage.reset();
        assert!(
            read_retained_oplog_evidence(&service, &owner, test_fingerprint(), &[index])
                .await
                .unwrap()
                .is_some()
        );
        reads.push(storage.reads());
    }

    assert!(
        reads[1] < reads[0],
        "evidence at the tail must not read the history before it: {reads:?}"
    );
}

#[test]
#[test_r::timeout("60s")]
async fn quiescent_recovery_caches_only_read_new_committed_suffixes() {
    use crate::services::oplog::tests::ReadCountingIndexedStorage;

    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let oplog_service = Arc::new(
        PrimaryOplogService::new(
            storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            10000,
            10000,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let service = DefaultWorkerService::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        Arc::new(ShardServiceDefault::new()),
        oplog_service.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let mut owners = Vec::new();
    for number in 0..1025 {
        let owner = owned_agent(&format!("quiescent-{number}"));
        let key = test_invocation_id("finished".into());
        let session = session_key(&owner, &key);
        let oplog = create_oplog(oplog_service.as_ref(), &owner).await;
        append_session(oplog.as_ref(), prepared_record(&owner, &key)).await;
        let committed = append_session(
            oplog.as_ref(),
            StreamSessionRecord::Finished(StreamSessionFinishedRecord {
                format_version: 1,
                session_key: local_registration(&session),
                result: Ok(()),
            }),
        )
        .await;
        oplog.commit(CommitLevel::Always).await.unwrap();
        let mut cache = crate::worker::DurableTopologyRecoveryCache::default();
        cache
            .refresh_through(
                committed,
                oplog.as_ref(),
                &service,
                &owner,
                AgentMode::Durable,
                session.callee_fingerprint,
            )
            .await
            .unwrap();
        assert!(cache.dirty.is_empty());
        owners.push((owner, session.callee_fingerprint, oplog, committed, cache));
    }

    storage.reset();
    for (owner, fingerprint, oplog, committed, cache) in &mut owners {
        cache
            .refresh_through(
                *committed,
                oplog.as_ref(),
                &service,
                owner,
                AgentMode::Durable,
                *fingerprint,
            )
            .await
            .unwrap();
        assert!(cache.dirty.is_empty());
    }
    assert_eq!(storage.reads(), 0, "idle history must not reopen storage");

    let (owner, fingerprint, oplog, committed, cache) = &mut owners[0];
    let next = test_invocation_id("new-session".into());
    let suffix = append_session(oplog.as_ref(), prepared_record(owner, &next)).await;
    cache
        .refresh_through(
            *committed,
            oplog.as_ref(),
            &service,
            owner,
            AgentMode::Durable,
            *fingerprint,
        )
        .await
        .unwrap();
    assert!(
        cache.dirty.is_empty(),
        "buffered work is not published demand"
    );
    oplog.commit(CommitLevel::Always).await.unwrap();
    cache
        .refresh_through(
            suffix,
            oplog.as_ref(),
            &service,
            owner,
            AgentMode::Durable,
            *fingerprint,
        )
        .await
        .unwrap();
    assert_eq!(cache.dirty, HashSet::from([session_key(owner, &next)]));
}

#[test]
#[test_r::timeout("30s")]
async fn recovery_cache_refolds_a_cut_committed_after_its_snapshot() {
    use golem_common::model::durable_stream::StreamForkCutRecord;
    use golem_common::model::regions::OplogRegion;

    let oplog_service = Arc::new(
        PrimaryOplogService::new(
            Arc::new(InMemoryIndexedStorage::new()),
            Arc::new(InMemoryBlobStorage::new()),
            1000,
            1000,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let service = DefaultWorkerService::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        Arc::new(ShardServiceDefault::new()),
        oplog_service.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let owner = owned_agent("cached-cut");
    let key = test_invocation_id("discarded".into());
    let fingerprint = session_key(&owner, &key).callee_fingerprint;
    let oplog = create_oplog(oplog_service.as_ref(), &owner).await;
    append_session(oplog.as_ref(), prepared_record(&owner, &key)).await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let mut cache = crate::worker::DurableTopologyRecoveryCache::default();
    cache
        .refresh(
            oplog.as_ref(),
            &service,
            &owner,
            AgentMode::Durable,
            fingerprint,
        )
        .await
        .unwrap();
    assert_eq!(cache.sessions.len(), 1);
    let region = OplogRegion {
        start: OplogIndex::INITIAL.next(),
        end: oplog.current_oplog_index().await,
    };
    let marker = DurableStreamOplogRecord::Session(
        None,
        Box::new(StreamSessionRecord::ForkCut(StreamForkCutRecord {
            format_version: 1,
            request_hash: vec![0; 32],
            creation_fingerprint: fingerprint,
            export: None,
            cut_index: OplogIndex::INITIAL,
            revert: Some(region.clone()),
            epoch_floor: 2,
            selected_stream_id: None,
            retained_through: None,
        })),
    )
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
    // An uncommitted cut must fail closed, rather than repeatedly reloading an old index.
    assert!(
        cache
            .refresh(
                oplog.as_ref(),
                &service,
                &owner,
                AgentMode::Durable,
                fingerprint
            )
            .await
            .is_err()
    );
    oplog.commit(CommitLevel::Always).await.unwrap();
    cache
        .refresh(
            oplog.as_ref(),
            &service,
            &owner,
            AgentMode::Durable,
            fingerprint,
        )
        .await
        .unwrap();
    assert!(cache.sessions.is_empty());
    assert!(cache.dirty.is_empty());
    append_session(oplog.as_ref(), prepared_record(&owner, &key)).await;
    cache
        .refresh(
            oplog.as_ref(),
            &service,
            &owner,
            AgentMode::Durable,
            fingerprint,
        )
        .await
        .unwrap();
    assert_eq!(cache.sessions.len(), 1);
    assert_eq!(cache.dirty.len(), 1);
}

#[test]
#[test_r::timeout("30s")]
async fn reverted_session_is_absent_from_warm_and_cold_indexes_across_empty_chunks() {
    use golem_common::model::durable_stream::StreamForkCutRecord;
    use golem_common::model::regions::OplogRegion;

    futures::stream::iter([false, true])
        .for_each(|warm| async move {
            let (service, _, oplog_service) = service_with_oplog().await;
            let id = owned_agent("reverted-session");
            let key = test_invocation_id("discarded".into());
            let fingerprint = session_key(&id, &key).callee_fingerprint;
            let mut metadata = agent_metadata(&id);
            metadata.fingerprint = fingerprint;
            let oplog = oplog_service
                .create_fresh(
                    &mut oplog_service.lock_lifecycle(&id.agent_id).await,
                    &id,
                    AgentMode::Durable,
                    create_entry(&id, AgentMode::Durable, metadata.created_by, fingerprint),
                    metadata,
                    stale_status(),
                    suspended_status(),
                    None,
                )
                .await
                .unwrap();
            append_session(oplog.as_ref(), prepared_record(&id, &key)).await;
            futures::stream::iter(0..2050)
                .for_each(|_| async {
                    append_memory_hint(oplog.as_ref()).await;
                })
                .await;
            oplog.commit(CommitLevel::Always).await.unwrap();
            let end = oplog.current_oplog_index().await;
            if warm {
                assert!(
                    service
                        .stream_session_index
                        .lookup_persisted(&id, AgentMode::Durable, fingerprint, end, &key)
                        .await
                        .unwrap()
                        .is_some()
                );
            }
            let region = OplogRegion {
                start: OplogIndex::INITIAL.next(),
                end,
            };
            let cut = StreamSessionRecord::ForkCut(StreamForkCutRecord {
                format_version: 1,
                request_hash: vec![0; 32],
                creation_fingerprint: fingerprint,
                export: None,
                cut_index: OplogIndex::INITIAL,
                revert: Some(region.clone()),
                epoch_floor: 2,
                selected_stream_id: None,
                retained_through: None,
            });
            let marker_entry =
                DurableStreamOplogRecord::Session(None, Box::new(cut)).into_inline_entry();
            oplog
                .add_pair(
                    OplogEntry::revert(
                        region,
                        ComponentRevision::INITIAL,
                        Box::new(golem_common::model::caller::Caller::anonymous()),
                    ),
                    Box::new(move |_| marker_entry),
                )
                .await
                .unwrap();
            oplog.commit(CommitLevel::Always).await.unwrap();
            let marker = oplog.current_oplog_index().await;
            assert!(
                service
                    .stream_session_index
                    .lookup_persisted(&id, AgentMode::Durable, fingerprint, marker, &key)
                    .await
                    .unwrap()
                    .is_none(),
                "deleted session survived (warm={warm})"
            );
            assert!(
                service
                    .lookup_durable_stream_recovery_metadata(&id, AgentMode::Durable, fingerprint,)
                    .await
                    .unwrap()
                    .sessions
                    .is_empty()
            );

            // The same invocation key can be accepted again after its old preparation is deleted.
            let prepared = append_session(oplog.as_ref(), prepared_record(&id, &key)).await;
            oplog.commit(CommitLevel::Always).await.unwrap();
            let state = service
                .stream_session_index
                .lookup_persisted(&id, AgentMode::Durable, fingerprint, prepared, &key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(state.first_prepared, Some(prepared));
            assert_eq!(
                service
                    .lookup_durable_stream_recovery_metadata(&id, AgentMode::Durable, fingerprint,)
                    .await
                    .unwrap()
                    .sessions
                    .len(),
                1
            );
        })
        .await;
}

#[test]
#[test_r::timeout("30s")]
async fn a_retained_unreadable_session_entry_fails_the_lookup_without_an_append() {
    use crate::durable_host::durable_stream::SessionError;
    use crate::services::oplog::OplogReadError;

    let (service, _, oplog_service) = service_with_oplog().await;
    let id = owned_agent("retained-corrupt-session");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = test_invocation_id("retained".into());
    append_session(oplog.as_ref(), prepared_record(&id, &key)).await;
    let broken = oplog
        .add(OplogEntry::StreamSession {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            record: OplogPayload::SerializedInline {
                bytes: vec![255],
                cached: None,
            },
            summary: None,
        })
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    let result = service
        .stream_session_index
        .lookup_persisted(&id, AgentMode::Durable, test_fingerprint(), broken, &key)
        .await;
    let Err(SessionError::Unreadable(error)) = result else {
        panic!("a retained unreadable entry must fail the lookup: {result:?}");
    };
    assert_eq!(error.agent_id, id.agent_id);
    assert!(
        matches!(&error.error, OplogReadError::Corruption { detail, .. }
            if detail.contains(&broken.to_string())),
        "the error names the unreadable entry: {error:?}"
    );
    assert_eq!(
        oplog.current_oplog_index().await,
        broken,
        "a failed history read appends nothing"
    );
}

#[test]
#[test_r::timeout("30s")]
async fn self_revert_retains_foreign_consumer_prefix_across_partial_page_and_replaces_tail() {
    use golem_common::model::durable_stream::{
        StreamConsumerItemValueRecord, StreamForkCutRecord, StreamOffset,
    };
    use golem_common::model::regions::OplogRegion;

    let (service, kv, oplog_service) = service_with_oplog().await;
    let owner = owned_agent("consumer-journal-owner");
    let mut foreign = owner.clone();
    foreign.agent_id = crate::test_agent_id("source-journal-owner");
    let local_key = test_invocation_id("original-rpc".into());
    let local_session = session_key(&owner, &local_key);
    let foreign_session = session_key(&foreign, &local_key);
    let fingerprint = local_session.callee_fingerprint;
    let mut metadata = agent_metadata(&owner);
    metadata.fingerprint = fingerprint;
    let oplog = oplog_service
        .create_fresh(
            &mut oplog_service.lock_lifecycle(&owner.agent_id).await,
            &owner,
            AgentMode::Durable,
            create_entry(&owner, AgentMode::Durable, metadata.created_by, fingerprint),
            metadata,
            stale_status(),
            suspended_status(),
            None,
        )
        .await
        .unwrap();
    append_session(
        oplog.as_ref(),
        prepared_with_reader(&foreign, &foreign_session.idempotency_key),
    )
    .await;
    let reader = local_reader(OplogIndex::from_u64(2), 0);
    let mut retained = Vec::new();
    for ordinal in 0..259 {
        retained.push(
            append_session(
                oplog.as_ref(),
                StreamSessionRecord::ConsumerItemValue(StreamConsumerItemValueRecord {
                    format_version: golem_common::base_model::durable_stream::STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                    observation: golem_common::base_model::durable_stream::StreamConsumerObservation::Host,
                    reobserves: None,
                    session_key: local_registration(&foreign_session),
                    reader_id: reader,
                    source_offset: StreamOffset::new(OplogIndex::from_u64(ordinal + 1), 0),
                    consumer_read_ordinal: ordinal,
                    value: vec![ordinal as u8],
                    packed_u8: true,
                    recursive_mappings: vec![],
                }),
            )
            .await,
        );
    }
    let fork = append_session(
        oplog.as_ref(),
        StreamSessionRecord::ForkCut(StreamForkCutRecord {
            format_version: 1,
            request_hash: vec![0; 32],
            creation_fingerprint: fingerprint,
            export: None,
            cut_index: oplog.current_oplog_index().await,
            revert: None,
            epoch_floor: 1,
            selected_stream_id: None,
            retained_through: None,
        }),
    )
    .await;
    let mut removed = Vec::new();
    for ordinal in 259..262 {
        removed.push(
            append_session(
                oplog.as_ref(),
                StreamSessionRecord::ConsumerItemValue(StreamConsumerItemValueRecord {
                    format_version: golem_common::base_model::durable_stream::STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                    observation: golem_common::base_model::durable_stream::StreamConsumerObservation::Host,
                    reobserves: None,
                    session_key: local_registration(&local_session),
                    reader_id: reader,
                    source_offset: StreamOffset::new(OplogIndex::from_u64(ordinal + 1), 0),
                    consumer_read_ordinal: ordinal,
                    value: vec![ordinal as u8],
                    packed_u8: true,
                    recursive_mappings: vec![],
                }),
            )
            .await,
        );
    }
    oplog.commit(CommitLevel::Always).await.unwrap();

    let region = OplogRegion {
        start: removed[0],
        end: *removed.last().unwrap(),
    };
    service
        .stream_session_index
        .catch_up(&owner, AgentMode::Durable, fingerprint, region.end)
        .await
        .unwrap();
    assert_eq!(
        service
            .read_durable_stream_consumer_page(
                &owner,
                AgentMode::Durable,
                fingerprint,
                &local_session,
                reader,
                1,
            )
            .await
            .unwrap(),
        retained[256..]
            .iter()
            .chain(&removed)
            .copied()
            .collect::<Vec<_>>()
    );
    let cut = StreamSessionRecord::ForkCut(StreamForkCutRecord {
        format_version: 1,
        request_hash: vec![1; 32],
        creation_fingerprint: fingerprint,
        export: None,
        cut_index: fork,
        revert: Some(region.clone()),
        epoch_floor: 2,
        selected_stream_id: None,
        retained_through: None,
    });
    let marker = DurableStreamOplogRecord::Session(None, Box::new(cut)).into_inline_entry();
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
    oplog.commit(CommitLevel::Always).await.unwrap();

    let expected_second_page = retained[256..].to_vec();
    service
        .stream_session_index
        .catch_up(
            &owner,
            AgentMode::Durable,
            fingerprint,
            oplog.current_oplog_index().await,
        )
        .await
        .unwrap();
    assert_eq!(
        service
            .read_durable_stream_consumer_page(
                &owner,
                AgentMode::Durable,
                fingerprint,
                &local_session,
                reader,
                1,
            )
            .await
            .unwrap(),
        expected_second_page
    );
    let cold = DefaultWorkerService::new(
        kv,
        Arc::new(ShardServiceDefault::new()),
        oplog_service,
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    assert_eq!(
        cold.read_durable_stream_consumer_page(
            &owner,
            AgentMode::Durable,
            fingerprint,
            &local_session,
            reader,
            1,
        )
        .await
        .unwrap(),
        expected_second_page
    );
    let replacement = append_session(
        oplog.as_ref(),
        StreamSessionRecord::ConsumerItemValue(StreamConsumerItemValueRecord {
            format_version:
                golem_common::base_model::durable_stream::STREAM_CONSUMER_RECORD_FORMAT_VERSION,
            observation: golem_common::base_model::durable_stream::StreamConsumerObservation::Host,
            reobserves: None,
            session_key: local_registration(&local_session),
            reader_id: reader,
            source_offset: StreamOffset::new(OplogIndex::from_u64(260), 0),
            consumer_read_ordinal: 259,
            value: vec![99],
            packed_u8: true,
            recursive_mappings: vec![],
        }),
    )
    .await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    cold.stream_session_index
        .catch_up(
            &owner,
            AgentMode::Durable,
            fingerprint,
            oplog.current_oplog_index().await,
        )
        .await
        .unwrap();
    assert_eq!(
        cold.read_durable_stream_consumer_page(
            &owner,
            AgentMode::Durable,
            fingerprint,
            &local_session,
            reader,
            1,
        )
        .await
        .unwrap(),
        retained[256..]
            .iter()
            .copied()
            .chain(std::iter::once(replacement))
            .collect::<Vec<_>>()
    );
}

#[test]
#[test_r::timeout("30s")]
async fn concurrent_index_services_refold_same_paired_revert_without_stale_rows() {
    use golem_common::model::durable_stream::{
        StreamConsumerItemValueRecord, StreamForkCutRecord, StreamOffset,
    };
    use golem_common::model::regions::OplogRegion;

    let (first, kv, oplog_service) = service_with_oplog().await;
    let second = DefaultWorkerService::new(
        kv.clone(),
        Arc::new(ShardServiceDefault::new()),
        oplog_service.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let owner = owned_agent("concurrent-refold");
    let key = test_invocation_id("session".into());
    let session = session_key(&owner, &key);
    let fingerprint = session.callee_fingerprint;
    let mut metadata = agent_metadata(&owner);
    metadata.fingerprint = fingerprint;
    let oplog = oplog_service
        .create_fresh(
            &mut oplog_service.lock_lifecycle(&owner.agent_id).await,
            &owner,
            AgentMode::Durable,
            create_entry(&owner, AgentMode::Durable, metadata.created_by, fingerprint),
            metadata,
            stale_status(),
            suspended_status(),
            None,
        )
        .await
        .unwrap();
    append_session(oplog.as_ref(), prepared_with_reader(&owner, &key)).await;
    let reader = local_reader(OplogIndex::from_u64(2), 0);
    let mut retained = Vec::new();
    for ordinal in 0..259 {
        retained.push(
            append_session(
                oplog.as_ref(),
                StreamSessionRecord::ConsumerItemValue(StreamConsumerItemValueRecord {
                    format_version: golem_common::base_model::durable_stream::STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                    observation: golem_common::base_model::durable_stream::StreamConsumerObservation::Host,
                    reobserves: None,
                    session_key: local_registration(&session),
                    reader_id: reader,
                    source_offset: StreamOffset::new(OplogIndex::from_u64(ordinal + 1), 0),
                    consumer_read_ordinal: ordinal,
                    value: vec![ordinal as u8],
                    packed_u8: true,
                    recursive_mappings: vec![],
                }),
            )
            .await,
        );
    }
    oplog.commit(CommitLevel::Always).await.unwrap();
    let horizon = oplog.current_oplog_index().await;
    let (warm_first, warm_second) = tokio::join!(
        first.stream_session_index.lookup_persisted(
            &owner,
            AgentMode::Durable,
            fingerprint,
            horizon,
            &key
        ),
        second.stream_session_index.lookup_persisted(
            &owner,
            AgentMode::Durable,
            fingerprint,
            horizon,
            &key
        ),
    );
    assert!(warm_first.unwrap().is_some());
    assert!(warm_second.unwrap().is_some());
    let mut removed = Vec::new();
    for ordinal in 259..262 {
        removed.push(
            append_session(
                oplog.as_ref(),
                StreamSessionRecord::ConsumerItemValue(StreamConsumerItemValueRecord {
                    format_version: golem_common::base_model::durable_stream::STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                    observation: golem_common::base_model::durable_stream::StreamConsumerObservation::Host,
                    reobserves: None,
                    session_key: local_registration(&session),
                    reader_id: reader,
                    source_offset: StreamOffset::new(OplogIndex::from_u64(ordinal + 1), 0),
                    consumer_read_ordinal: ordinal,
                    value: vec![ordinal as u8],
                    packed_u8: true,
                    recursive_mappings: vec![],
                }),
            )
            .await,
        );
    }
    let region = OplogRegion {
        start: removed[0],
        end: *removed.last().unwrap(),
    };
    oplog.commit(CommitLevel::Always).await.unwrap();
    first
        .stream_session_index
        .catch_up(&owner, AgentMode::Durable, fingerprint, region.end)
        .await
        .unwrap();
    assert_eq!(
        first
            .read_durable_stream_consumer_page(
                &owner,
                AgentMode::Durable,
                fingerprint,
                &session,
                reader,
                1
            )
            .await
            .unwrap(),
        retained[256..]
            .iter()
            .chain(&removed)
            .copied()
            .collect::<Vec<_>>()
    );
    let cut = StreamSessionRecord::ForkCut(StreamForkCutRecord {
        format_version: 1,
        request_hash: vec![2; 32],
        creation_fingerprint: fingerprint,
        export: None,
        cut_index: horizon,
        revert: Some(region.clone()),
        epoch_floor: 2,
        selected_stream_id: None,
        retained_through: None,
    });
    let marker = DurableStreamOplogRecord::Session(None, Box::new(cut)).into_inline_entry();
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
    oplog.commit(CommitLevel::Always).await.unwrap();
    let expected = retained[256..].to_vec();
    let (left_control, right_control) = tokio::join!(
        first.lookup_durable_stream_control_metadata(
            &owner,
            AgentMode::Durable,
            fingerprint,
            &session,
        ),
        second.lookup_durable_stream_control_metadata(
            &owner,
            AgentMode::Durable,
            fingerprint,
            &session,
        ),
    );
    assert_eq!(
        left_control.unwrap().consumer_record_counts().get(&reader),
        Some(&259)
    );
    assert_eq!(
        right_control.unwrap().consumer_record_counts().get(&reader),
        Some(&259)
    );
    let (left, right) = tokio::join!(
        first.read_durable_stream_consumer_page(
            &owner,
            AgentMode::Durable,
            fingerprint,
            &session,
            reader,
            1
        ),
        second.read_durable_stream_consumer_page(
            &owner,
            AgentMode::Durable,
            fingerprint,
            &session,
            reader,
            1
        ),
    );
    assert_eq!(left.unwrap(), expected);
    assert_eq!(right.unwrap(), expected);
    let cold = DefaultWorkerService::new(
        kv,
        Arc::new(ShardServiceDefault::new()),
        oplog_service,
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    assert_eq!(
        cold.read_durable_stream_consumer_page(
            &owner,
            AgentMode::Durable,
            fingerprint,
            &session,
            reader,
            1
        )
        .await
        .unwrap(),
        expected
    );
}

async fn append_pending_invocation(oplog: &dyn Oplog, key: &InvocationId) -> OplogIndex {
    oplog
        .add(OplogEntry::pending_agent_invocation(
            None,
            *key,
            Box::new(InvocationRequestOperation::SaveSnapshot),
            OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::SaveSnapshot {
                caller: golem_common::model::caller::Caller::anonymous(),
            })),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
            Default::default(),
            true,
        ))
        .await
        .expect("oplog write")
}

fn attached_record(
    session_key: StreamInvocationId,
    attachment_id: AttachmentId,
    attempt_id: AttemptId,
    epoch: u64,
    pending_invocation_oplog_index: OplogIndex,
) -> StreamSessionRecord {
    let StreamSessionRecord::Prepared(prepared) = prepared_record(
        &OwnedAgentId::new(session_key.callee_environment_id, &session_key.callee),
        &session_key.idempotency_key,
    ) else {
        unreachable!()
    };
    StreamSessionRecord::Attached(StreamSessionAttachedRecord {
        format_version: 1,
        session_key: session_key.idempotency_key,
        acceptance: prepared.acceptance(),
        attachment_id,
        attempt_id,
        epoch,
        pending_invocation_oplog_index,
    })
}

fn detached_record(
    session_key: StreamInvocationId,
    attachment_id: AttachmentId,
    attempt_id: AttemptId,
    epoch: u64,
) -> StreamSessionRecord {
    StreamSessionRecord::Detached(StreamSessionDetachedRecord {
        format_version: 1,
        session_key: session_key.idempotency_key,
        attachment_id,
        owner_attempt_id: attempt_id,
        epoch,
    })
}

fn completed(first: u64, finished: u64) -> DurableStreamSessionStatus {
    DurableStreamSessionStatus {
        first_prepared: Some(OplogIndex::from_u64(first)),
        prepared: Some(OplogIndex::from_u64(first)),
        invocation_result: None,
        finished: Some(OplogIndex::from_u64(finished)),
        ..Default::default()
    }
}

#[test]
async fn forwarding_intent_reservation_is_indexed_in_both_owner_local_sessions() {
    use crate::durable_host::durable_stream::DurableStreamStore;
    use golem_common::model::durable_stream::{
        StreamReaderForwardDestination, StreamReaderForwardIntentRecord,
        StreamReaderForwardPublication,
    };

    let (service, kv, oplog_service) = service_with_oplog().await;
    let owner = owned_agent("forward-reservation");
    let oplog = create_oplog(oplog_service.as_ref(), &owner).await;
    let source = session_key(&owner, &test_invocation_id("source".into()));
    let destination = session_key(&owner, &test_invocation_id("destination".into()));
    let prepared = prepared_with_reader(&owner, &source.idempotency_key);
    let StreamSessionRecord::Prepared(record) = &prepared else {
        unreachable!()
    };
    let mut binding = record.stream_mappings[0].clone();
    binding.transport_stream_id = 37;
    let introduction = append_session(oplog.as_ref(), prepared).await;
    let reader = local_reader(introduction, 0);
    let intent = StreamReaderForwardIntentRecord {
        format_version: 1,
        session_key: local_registration(&source),
        reader_id: reader,
        destination: StreamReaderForwardDestination::SessionBinding {
            session_key: local_registration(&destination),
            binding,
            publication: StreamReaderForwardPublication::InvocationInput,
        },
    };
    let index = append_session(
        oplog.as_ref(),
        StreamSessionRecord::ReaderForwardIntent(intent.clone()),
    )
    .await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let from_source = service
        .lookup_durable_stream_control_metadata(
            &owner,
            AgentMode::Durable,
            source.callee_fingerprint,
            &source,
        )
        .await
        .unwrap();
    assert_eq!(
        from_source.reader_forward_intent(reader).unwrap(),
        Some(&(index, intent.clone()))
    );
    assert!(from_source.incoming_reader_forwards().is_empty());
    let producer = DurableStreamStore::load(
        oplog,
        owner.environment_id,
        owner.agent_id,
        source.callee_fingerprint,
        None,
    )
    .await
    .unwrap();
    let mut local = SessionControlMetadata::default();
    producer
        .refresh_control_metadata(&destination, &mut local)
        .await
        .unwrap();
    let reopened = DefaultWorkerService::new(
        kv,
        Arc::new(ShardServiceDefault::new()),
        oplog_service,
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let persisted = reopened
        .lookup_durable_stream_control_metadata(
            &owner,
            AgentMode::Durable,
            destination.callee_fingerprint,
            &destination,
        )
        .await
        .unwrap();
    assert_eq!(persisted, local);
    assert_eq!(
        persisted.incoming_reader_forwards().get(&index),
        Some(&intent)
    );
    assert_eq!(persisted.next_reserved_transport_stream_id().unwrap(), 38);
    assert!(
        persisted
            .recoverable_mappings_after(OplogIndex::NONE)
            .mappings
            .is_empty()
    );
    assert_eq!(persisted.topology_count(), 0);
    assert!(
        persisted.reader_forward_intent(reader).is_err(),
        "destination must not acquire source reader authority"
    );
}

#[test]
async fn persisted_control_projection_reopens_without_history_and_catches_committed_suffix() {
    use crate::services::oplog::tests::ReadCountingIndexedStorage;
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let kv = Arc::new(InMemoryKeyValueStorage::new());
    let oplog_service = Arc::new(
        PrimaryOplogService::new(
            storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            10000,
            10000,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let make_service = || {
        DefaultWorkerService::new(
            kv.clone(),
            Arc::new(ShardServiceDefault::new()),
            oplog_service.clone(),
            Arc::new(UnusedComponentService),
            Arc::new(GolemConfig::default()),
        )
    };
    let service = make_service();
    let id = owned_agent("control-projection");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = session_key(&id, &test_invocation_id("result".into()));
    append_session(oplog.as_ref(), prepared_record(&id, &key.idempotency_key)).await;
    for _ in 0..2050 {
        append_memory_hint(oplog.as_ref()).await;
    }
    let result = oplog
        .add(returned_entry(key.idempotency_key, vec![42; 8192]))
        .await
        .unwrap();
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    storage.reset();
    let metadata = service
        .lookup_durable_stream_control_metadata(&id, AgentMode::Durable, test_fingerprint(), &key)
        .await
        .unwrap();
    assert_eq!(metadata.result_position(), Some(result));
    assert!(
        storage.reads() >= 4,
        "initial catchup must read multiple chunks"
    );
    assert!(
        serialize(&metadata).unwrap().len() < 1024,
        "result bytes must not enter the metadata snapshot"
    );

    let reopened = make_service();
    storage.reset();
    let metadata = reopened
        .lookup_durable_stream_control_metadata(&id, AgentMode::Durable, test_fingerprint(), &key)
        .await
        .unwrap();
    assert_eq!(metadata.result_position(), Some(result));
    assert_eq!(
        storage.reads(),
        1,
        "only the committed tip probe is needed after reopening"
    );
    let mut other_key = key.clone();
    other_key.callee_fingerprint = AgentFingerprint::new();
    assert!(
        reopened
            .lookup_durable_stream_control_metadata(
                &id,
                AgentMode::Durable,
                test_fingerprint(),
                &other_key
            )
            .await
            .unwrap()
            .result_position()
            .is_none()
    );

    let finished = append_session(
        oplog.as_ref(),
        StreamSessionRecord::Finished(StreamSessionFinishedRecord {
            format_version: 1,
            session_key: local_registration(&key),
            result: Ok(()),
        }),
    )
    .await;
    // A DB-direct lookup must not expose a buffered local append.
    assert!(
        reopened
            .lookup_durable_stream_control_metadata(
                &id,
                AgentMode::Durable,
                test_fingerprint(),
                &key
            )
            .await
            .unwrap()
            .finished_position()
            .is_none()
    );
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    storage.reset();
    let metadata = reopened
        .lookup_durable_stream_control_metadata(&id, AgentMode::Durable, test_fingerprint(), &key)
        .await
        .unwrap();
    assert_eq!(metadata.finished_position(), Some(finished));
    assert_eq!(metadata.covered_through(), finished);
    assert_eq!(
        storage.reads(),
        2,
        "the tip and one uncovered suffix read are sufficient"
    );

    let consumer_key = session_key(&id, &test_invocation_id("consumer".into()));
    let stream = local_reader(OplogIndex::from_u64(2), 0);
    let other_stream = local_reader(OplogIndex::from_u64(2), 1);
    let mut expected = Vec::new();
    for ordinal in 0..600 {
        for target in [stream, other_stream] {
            let index = append_session(
                oplog.as_ref(),
                StreamSessionRecord::ConsumerItemValue(
                    golem_common::model::durable_stream::StreamConsumerItemValueRecord {
                        format_version: golem_common::base_model::durable_stream::STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                        observation: golem_common::base_model::durable_stream::StreamConsumerObservation::Host,
                        reobserves: None,
                        session_key: remote_registration(&consumer_key),
                        reader_id: target,
                        source_offset: golem_common::model::durable_stream::StreamOffset::new(
                            OplogIndex::from_u64(ordinal + 1),
                            0,
                        ),
                        consumer_read_ordinal: ordinal,
                        value: vec![7; 4096],
                        packed_u8: false,
                        recursive_mappings: vec![],
                    },
                ),
            )
            .await;
            if target == stream {
                expected.push(index);
            }
        }
    }
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    let status = AgentStatusRecord {
        oplog_idx: oplog.current_oplog_index().await,
        has_durable_stream_history: true,
        ..Default::default()
    };
    assert!(!status.durable_stream_sessions.has_history());
    reopened
        .write_cached_status(&id, AgentFingerprint(uuid::Uuid::nil()), None, status)
        .await
        .unwrap();
    storage.reset();
    let metadata = reopened
        .lookup_durable_stream_control_metadata(
            &id,
            AgentMode::Durable,
            test_fingerprint(),
            &consumer_key,
        )
        .await
        .unwrap();
    assert_eq!(metadata.consumer_record_count(stream), 600);
    assert_eq!(
        storage.reads(),
        1,
        "caller-only status flush must cover the journal before cold lookup"
    );
    assert!(
        serialize(&metadata).unwrap().len() < 1024,
        "journal lifetime must not grow the session snapshot"
    );
    let mut actual = Vec::new();
    storage.reset();
    for page in 0..3 {
        actual.extend(
            reopened
                .read_durable_stream_consumer_page(
                    &id,
                    AgentMode::Durable,
                    test_fingerprint(),
                    &consumer_key,
                    stream,
                    page,
                )
                .await
                .unwrap(),
        );
    }
    assert_eq!(actual, expected);
    assert_eq!(
        storage.reads(),
        0,
        "journal index pages must not fetch payloads or oplog ranges"
    );

    let mut active = Vec::new();
    for number in 0..320 {
        let record = prepared_record(&id, &test_invocation_id(format!("recover-{number}")));
        let StreamSessionRecord::Prepared(prepared) = &record else {
            unreachable!();
        };
        active.push(prepared.attempt.session_key.clone());
        append_session(oplog.as_ref(), record).await;
    }
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    let recovery = reopened
        .lookup_durable_stream_recovery_metadata(&id, AgentMode::Durable, test_fingerprint())
        .await
        .unwrap();
    assert_eq!(recovery.sessions.len(), 320);
    let mut cache = crate::worker::DurableTopologyRecoveryCache::default();
    storage.reset();
    cache
        .refresh(
            oplog.as_ref(),
            &reopened,
            &id,
            AgentMode::Durable,
            key.callee_fingerprint,
        )
        .await
        .unwrap();
    assert_eq!(cache.sessions.len(), 320);
    assert_eq!(
        storage.reads(),
        1,
        "cold recovery uses the catalogue, not agent history"
    );
    cache.dirty.clear();
    storage.reset();
    cache
        .refresh(
            oplog.as_ref(),
            &reopened,
            &id,
            AgentMode::Durable,
            key.callee_fingerprint,
        )
        .await
        .unwrap();
    assert!(cache.dirty.is_empty());
    assert_eq!(
        storage.reads(),
        0,
        "unchanged recovery has no storage reads"
    );

    let record = prepared_record(&id, &test_invocation_id("raw-recovery".into()));
    let StreamSessionRecord::Prepared(prepared) = &record else {
        unreachable!();
    };
    let raw_key = prepared.attempt.session_key.clone();
    active.push(raw_key.clone());
    append_session(oplog.as_ref(), record).await;
    cache
        .refresh(
            oplog.as_ref(),
            &reopened,
            &id,
            AgentMode::Durable,
            key.callee_fingerprint,
        )
        .await
        .unwrap();
    assert!(
        cache.sessions.contains_key(&raw_key),
        "raw preparation must be visible before commit"
    );
    assert_eq!(cache.dirty, HashSet::from([raw_key]));
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    storage.reset();
    cache
        .refresh(
            oplog.as_ref(),
            &reopened,
            &id,
            AgentMode::Durable,
            key.callee_fingerprint,
        )
        .await
        .unwrap();
    assert_eq!(
        cache.sessions.len(),
        321,
        "commit buffer drain must not discard raw metadata"
    );
    assert_eq!(storage.reads(), 0);

    for key in active.iter().take(260) {
        append_session(
            oplog.as_ref(),
            StreamSessionRecord::Finished(StreamSessionFinishedRecord {
                format_version: 1,
                session_key: local_registration(key),
                result: Ok(()),
            }),
        )
        .await;
    }
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    let recovery = reopened
        .lookup_durable_stream_recovery_metadata(&id, AgentMode::Durable, test_fingerprint())
        .await
        .unwrap();
    assert_eq!(
        recovery
            .sessions
            .iter()
            .map(|(key, _)| key.clone())
            .collect::<HashSet<_>>(),
        active[260..].iter().cloned().collect()
    );
    let restarted = make_service();
    storage.reset();
    let recovery = restarted
        .lookup_durable_stream_recovery_metadata(&id, AgentMode::Durable, test_fingerprint())
        .await
        .unwrap();
    assert_eq!(recovery.sessions.len(), 61);
    assert_eq!(
        storage.reads(),
        1,
        "reopened catalogue must not reconstruct completed sessions"
    );
    cache
        .refresh(
            oplog.as_ref(),
            &reopened,
            &id,
            AgentMode::Durable,
            key.callee_fingerprint,
        )
        .await
        .unwrap();
    assert_eq!(cache.sessions.len(), 61);
    for key in active.iter().skip(260) {
        append_session(
            oplog.as_ref(),
            StreamSessionRecord::Finished(StreamSessionFinishedRecord {
                format_version: 1,
                session_key: local_registration(key),
                result: Ok(()),
            }),
        )
        .await;
    }
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    assert!(
        restarted
            .lookup_durable_stream_recovery_metadata(&id, AgentMode::Durable, test_fingerprint())
            .await
            .unwrap()
            .sessions
            .is_empty()
    );

    let mut historical = Vec::new();
    for epoch in 1..=2100 {
        let attempt = AttemptId(uuid::Uuid::new_v4());
        let offset = append_session(
            oplog.as_ref(),
            StreamSessionRecord::ResumeAttempt(
                golem_common::model::durable_stream::StreamSessionResumeAttemptRecord {
                    format_version: 1,
                    session_key: key.idempotency_key,
                    attempt: golem_common::model::durable_stream::ResumeAttemptDescriptor {
                        format_version: 1,
                        operation:
                            golem_common::model::durable_stream::StreamResumeOperation::Takeover,
                        session_key: key.clone(),
                        attachment_id: AttachmentId::primary(
                            id.environment_id,
                            &id.agent_id,
                            &key.idempotency_key,
                        )
                        .unwrap(),
                        expected_callee_fingerprint: key.callee_fingerprint,
                        attempt_id: attempt,
                        expected_epoch: epoch,
                        effective_identity: vec![],
                        cursors: vec![],
                        live_join_buffer_events: 1,
                    },
                    accepted_epoch: epoch + 1,
                },
            ),
        )
        .await;
        historical.push((attempt, offset));
    }
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");

    assert_eq!(
        restarted
            .lookup_durable_stream_resume_offset(
                &id,
                AgentMode::Durable,
                test_fingerprint(),
                &key,
                historical[0].0
            )
            .await
            .unwrap(),
        Some(historical[0].1)
    );
    restarted
        .lookup_durable_stream_control_metadata(&id, AgentMode::Durable, test_fingerprint(), &key)
        .await
        .unwrap();
    storage.reset();
    for (attempt, offset) in [historical[0], historical[1025], historical[2099]] {
        assert_eq!(
            restarted
                .lookup_durable_stream_resume_offset(
                    &id,
                    AgentMode::Durable,
                    test_fingerprint(),
                    &key,
                    attempt
                )
                .await
                .unwrap(),
            Some(offset)
        );
    }
    let mut other_key = key.clone();
    other_key.callee_fingerprint = AgentFingerprint::new();
    assert_eq!(
        restarted
            .lookup_durable_stream_resume_offset(
                &id,
                AgentMode::Durable,
                test_fingerprint(),
                &other_key,
                historical[0].0
            )
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        storage.reads(),
        4,
        "historical attempts only capture the committed tip, without history or payload reads"
    );
}

#[test]
async fn closed_remote_consumer_streams_leave_recovery_across_epochs() {
    use golem_common::model::durable_stream::*;
    use golem_schema::schema::SchemaFingerprintV1;
    let (service, _, oplog_service) = service_with_oplog().await;
    let owner = owned_agent("consumer");
    let remote = owned_agent("remote");
    let oplog = create_oplog(oplog_service.as_ref(), &owner).await;
    let key = session_key(&remote, &test_invocation_id("remote-session".into()));
    let consumer = session_key(&owner, &test_invocation_id("consumer-invocation".into()));
    let mut mappings = Vec::new();
    let mut attachments = Vec::new();
    for transport_stream_id in 0..2 {
        let handle = DurableStreamHandle {
            format_version: 1,
            stream_id: StreamId(uuid::Uuid::new_v4()),
            producer_environment_id: remote.environment_id,
            producer: remote.agent_id,
            expected_producer_fingerprint: key.callee_fingerprint,
            producer_generation: OplogIndex::NONE,
            source_invocation: key.clone(),
            component_revision: ComponentRevision::INITIAL,
            element_schema_fingerprint: SchemaFingerprintV1([0; 32]),
        };
        let mapping = StreamSessionMappingRecord {
            transport_stream_id,
            handle: handle.clone(),
            role: SessionStreamRole::Output,
        };
        let attachment = StreamAttachmentKey {
            attachment_id: AttachmentId::primary(
                remote.environment_id,
                &remote.agent_id,
                &key.idempotency_key,
            )
            .unwrap(),
            stream_id: handle.stream_id,
            epoch: 1,
            session_key: key.clone(),
            producer_environment_id: remote.environment_id,
            producer: remote.agent_id,
            expected_producer_fingerprint: key.callee_fingerprint,
            consumer_environment_id: owner.environment_id,
            consumer: owner.agent_id,
            expected_consumer_fingerprint: consumer.callee_fingerprint,
            consumer_invocation: consumer.clone(),
        };
        append_session(
            oplog.as_ref(),
            StreamSessionRecord::Mapping(StreamSessionMappingUpdateRecord {
                format_version: 1,
                session_key: StreamRegistrationInvocation::Remote(key.clone()),
                mapping: StreamBindingRecord::foreign(&mapping),
            }),
        )
        .await;
        for record in [
            StreamSessionRecord::TopologyPrepared(StreamTopologyPreparedRecord {
                format_version: 1,
                session_key: key.clone(),
                attachment: attachment.clone(),
                mapping: mapping.clone(),
            }),
            StreamSessionRecord::TopologyActivated(StreamTopologyActivatedRecord {
                format_version: 1,
                session_key: key.clone(),
                attachment: attachment.clone(),
                mapping: mapping.clone(),
            }),
        ] {
            assert!(record.has_supported_format());
            append_session(oplog.as_ref(), record).await;
        }
        mappings.push(mapping);
        attachments.push(attachment);
    }
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    let mut cache = crate::worker::DurableTopologyRecoveryCache::default();
    cache
        .refresh(
            oplog.as_ref(),
            &service,
            &owner,
            AgentMode::Durable,
            consumer.callee_fingerprint,
        )
        .await
        .unwrap();
    assert_eq!(cache.sessions.len(), 1);
    let readers = [
        local_reader(OplogIndex::from_u64(2), 0),
        local_reader(OplogIndex::from_u64(5), 0),
    ];
    append_session(
        oplog.as_ref(),
        StreamSessionRecord::ConsumerTerminal(StreamConsumerTerminalRecord {
            format_version:
                golem_common::base_model::durable_stream::STREAM_CONSUMER_RECORD_FORMAT_VERSION,
            observation: golem_common::base_model::durable_stream::StreamConsumerObservation::Host,
            reobserves: None,
            session_key: StreamRegistrationInvocation::Remote(key.clone()),
            reader_id: readers[0],
            source_offset: StreamOffset::new(OplogIndex::from_u64(100), 0),
            consumer_read_ordinal: 0,
            authored_by: golem_common::base_model::durable_stream::StreamTerminalAuthor::Guest,
            terminal: StreamTerminal::Finished,
        }),
    )
    .await;
    cache
        .refresh(
            oplog.as_ref(),
            &service,
            &owner,
            AgentMode::Durable,
            consumer.callee_fingerprint,
        )
        .await
        .unwrap();
    let pending = cache.sessions[&key]
        .recovery_topologies(&owner, &key)
        .unwrap();
    assert_eq!(
        pending.len(),
        1,
        "closing one stream must retain the other stream"
    );
    assert_eq!(
        pending[0].attachment_key.stream_id,
        attachments[1].stream_id
    );
    append_session(
        oplog.as_ref(),
        StreamSessionRecord::SourceUnavailable(StreamSourceUnavailableRecord {
            format_version: 1,
            session_key: StreamRegistrationInvocation::Remote(attachments[1].session_key.clone()),
            reader_id: readers[1],
            source_offset: StreamOffset::new(OplogIndex::from_u64(101), 0),
            consumer_read_ordinal: 0,
        }),
    )
    .await;
    cache
        .refresh(
            oplog.as_ref(),
            &service,
            &owner,
            AgentMode::Durable,
            consumer.callee_fingerprint,
        )
        .await
        .unwrap();
    assert!(
        cache.sessions.is_empty(),
        "raw closure must retire resident recovery work"
    );
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    assert!(
        service
            .lookup_durable_stream_recovery_metadata(&owner, AgentMode::Durable, test_fingerprint())
            .await
            .unwrap()
            .sessions
            .is_empty()
    );
    let metadata = service
        .lookup_durable_stream_control_metadata(
            &owner,
            AgentMode::Durable,
            test_fingerprint(),
            &key,
        )
        .await
        .unwrap();
    assert_eq!(
        metadata
            .topology_status(&attachments[0], Some(&mappings[0]))
            .unwrap(),
        crate::durable_host::durable_stream::ConsumerAttachmentStatus::Active,
        "retiring recovery must preserve historical topology evidence"
    );
    for (mut attachment, mapping) in attachments.into_iter().zip(mappings) {
        attachment.epoch = 2;
        append_session(
            oplog.as_ref(),
            StreamSessionRecord::TopologyPrepared(StreamTopologyPreparedRecord {
                format_version: 1,
                session_key: key.clone(),
                attachment,
                mapping,
            }),
        )
        .await;
    }
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    cache
        .refresh(
            oplog.as_ref(),
            &service,
            &owner,
            AgentMode::Durable,
            consumer.callee_fingerprint,
        )
        .await
        .unwrap();
    assert!(cache.sessions.is_empty());
    let mut restarted = crate::worker::DurableTopologyRecoveryCache::default();
    restarted
        .refresh(
            oplog.as_ref(),
            &service,
            &owner,
            AgentMode::Durable,
            consumer.callee_fingerprint,
        )
        .await
        .unwrap();
    assert!(
        restarted.sessions.is_empty(),
        "later epochs must not reopen journal-closed streams"
    );
}

#[test]
fn bounded_status_evicts_old_completed_sessions_but_retains_unfinished_session() {
    let mut index = DurableStreamSessionIndex::default();
    let old = test_invocation_id("oldest".into());
    index.insert(old, completed(1, 2));
    for n in 0..140 {
        index.insert(
            test_invocation_id(format!("completed-{n}")),
            completed(3 + n * 2, 4 + n * 2),
        );
    }
    let unfinished = test_invocation_id("unfinished".into());
    index.insert(
        unfinished,
        DurableStreamSessionStatus {
            first_prepared: Some(OplogIndex::from_u64(500)),
            prepared: Some(OplogIndex::from_u64(501)),
            invocation_result: None,
            finished: None,
            ..Default::default()
        },
    );

    assert!(index.has_history());
    assert!(
        index.get(&old).is_none(),
        "old completion must leave bounded status"
    );
    assert_eq!(index.iter().count(), 129);
    assert!(index.get(&unfinished).is_some());
}

fn test_route_scope() -> String {
    golem_common::model::durable_stream::durable_stream_route_scope("environment", "1", "route")
}

#[test]
async fn route_session_statuses_isolate_routes_and_survive_rebuild() {
    use golem_common::model::durable_stream::durable_stream_route_scope;

    let (service, _kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("route-sessions");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let public = "shared-name";
    let scopes = [
        durable_stream_route_scope("environment", "1", "first"),
        durable_stream_route_scope("environment", "1", "second"),
        durable_stream_route_scope("environment", "2", "first"),
        durable_stream_route_scope("other-environment", "1", "first"),
    ];
    let keys = scopes
        .iter()
        .map(|_| InvocationId(Uuid::new_v4()))
        .collect::<Vec<_>>();
    let prepare = |key: &InvocationId, scope: Option<String>| {
        let mut prepared = prepared_record(&id, key);
        let StreamSessionRecord::Prepared(record) = &mut prepared else {
            unreachable!()
        };
        record.public_session_id = public.into();
        record.route_scope = scope;
        record.expiry_policy = StreamSessionExpiryPolicy::Sliding { ttl_seconds: 10 };
        record.expiry_deadline_millis = Some(10_000);
        prepared
    };
    for (scope, key) in scopes.iter().zip(&keys) {
        append_accepted_session(oplog.as_ref(), prepare(key, Some(scope.clone()))).await;
    }
    let ordinary = InvocationId(Uuid::new_v4());
    append_accepted_session(oplog.as_ref(), prepare(&ordinary, None)).await;
    // An expiry with a stale deadline is ignored.
    append_session(
        oplog.as_ref(),
        StreamSessionRecord::Expired(StreamSessionExpiredRecord {
            format_version: 1,
            session_key: keys[1],
            public_session_id: public.into(),
            route_scope: scopes[1].clone(),
            expected_deadline_millis: 5_000,
            expired_at_millis: 10_000,
        }),
    )
    .await;
    append_session(
        oplog.as_ref(),
        StreamSessionRecord::Expired(StreamSessionExpiredRecord {
            format_version: 1,
            session_key: keys[0],
            public_session_id: public.into(),
            route_scope: scopes[0].clone(),
            expected_deadline_millis: 10_000,
            expired_at_millis: 10_000,
        }),
    )
    .await;
    oplog.commit(CommitLevel::Always).await.unwrap();

    for rebuild in [false, true] {
        if rebuild {
            service
                .stream_session_index
                .clear(&id, test_fingerprint())
                .await
                .unwrap();
        }
        for (index, (scope, key)) in scopes.iter().zip(&keys).enumerate() {
            let status = service
                .stream_session_index
                .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(status.route_scope.as_ref(), Some(scope));
            assert_eq!(status.public_session_id.as_deref(), Some(public));
            assert_eq!(status.expiry_deadline_millis, Some(10_000));
            assert_eq!(
                status.expired,
                index == 0,
                "rebuild {rebuild}, route {index}"
            );
        }
        let ordinary = service
            .stream_session_index
            .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &ordinary)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ordinary.route_scope, None);
    }
}

#[test]
async fn target_only_session_status_survives_transitions_and_rebuild() {
    let (service, _kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("target-only-binding");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = test_invocation_id("internal".into());
    let public = "report-42";
    let initialize = |deadline| {
        StreamSessionRecord::ExportForkInitialized(StreamExportForkInitializedRecord {
            format_version: 1,
            public_session_id: public.into(),
            route_scope: test_route_scope(),
            session_key: key,
            source_invocation: session_key(&id, &key),
            request_hash: vec![7; 32],
            expiry_policy: StreamSessionExpiryPolicy::Sliding { ttl_seconds: 10 },
            expiry_deadline_millis: Some(deadline),
        })
    };
    let records = vec![
        initialize(10_000),
        StreamSessionRecord::ExpiryRefreshed(StreamSessionExpiryRefreshedRecord {
            format_version: 1,
            session_key: key,
            public_session_id: public.into(),
            route_scope: test_route_scope(),
            expected_deadline_millis: 10_000,
            refreshed_at_millis: 10_000,
            deadline_millis: 20_000,
        }),
        initialize(10_000),
        StreamSessionRecord::Expired(StreamSessionExpiredRecord {
            format_version: 1,
            session_key: key,
            public_session_id: public.into(),
            route_scope: test_route_scope(),
            expected_deadline_millis: 20_000,
            expired_at_millis: 20_000,
        }),
        initialize(30_000),
    ];
    let mut indexed_records = Vec::new();
    for record in records {
        let index = append_session(oplog.as_ref(), record.clone()).await;
        indexed_records.push((index, record));
    }
    oplog.commit(CommitLevel::Always).await.unwrap();

    let expired = service
        .stream_session_index
        .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(expired.expiry_deadline_millis, Some(20_000));
    assert_eq!(
        expired.export_source_invocation,
        Some(session_key(&id, &key))
    );
    assert!(expired.expired);

    append_memory_hint(oplog.as_ref()).await;
    let cut = StreamSessionRecord::ForkCut(StreamForkCutRecord {
        format_version: 1,
        request_hash: vec![1; 32],
        creation_fingerprint: AgentFingerprint(id.agent_id.as_uuid()),
        export: None,
        cut_index: oplog.current_oplog_index().await,
        revert: None,
        epoch_floor: 1,
        selected_stream_id: None,
        retained_through: None,
    });
    let cut_index = append_session(oplog.as_ref(), cut.clone()).await;
    indexed_records.push((cut_index, cut));
    oplog.commit(CommitLevel::Always).await.unwrap();

    let inherited = service
        .stream_session_index
        .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &key)
        .await
        .unwrap()
        .unwrap();
    assert!(inherited.first_prepared.is_none());
    assert!(inherited.public_session_id.is_none());
    assert!(inherited.export_fork_initialized);
    assert_eq!(inherited.expiry_policy, StreamSessionExpiryPolicy::None);
    assert_eq!(inherited.expiry_deadline_millis, None);
    assert!(!inherited.expired);

    let replacement = initialize(40_000);
    let replacement_index = append_session(oplog.as_ref(), replacement.clone()).await;
    indexed_records.push((replacement_index, replacement));
    oplog.commit(CommitLevel::Always).await.unwrap();

    let status = service
        .stream_session_index
        .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.public_session_id.as_deref(), Some(public));
    assert_eq!(status.expiry_deadline_millis, Some(40_000));
    assert!(!status.expired);

    service
        .stream_session_index
        .clear(&id, test_fingerprint())
        .await
        .unwrap();
    let rebuilt = service
        .stream_session_index
        .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rebuilt.public_session_id.as_deref(), Some(public));
    assert_eq!(rebuilt.expiry_deadline_millis, Some(40_000));
    assert!(!rebuilt.expired);

    let mut in_memory = DurableStreamSessionIndex::default();
    for (index, record) in indexed_records {
        in_memory.apply_record(index, &record);
    }
    let status = in_memory.get(&key).unwrap();
    assert_eq!(status.public_session_id.as_deref(), Some(public));
    assert_eq!(status.expiry_deadline_millis, Some(40_000));
    assert!(!status.expired);
}

#[test]
async fn fork_cut_resets_inherited_session_expiry_after_partial_catch_up() {
    let (service, _kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("public-binding-fork");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = test_invocation_id("internal".into());
    let public = "report-42";
    let mut prepared = prepared_record(&id, &key);
    let StreamSessionRecord::Prepared(record) = &mut prepared else {
        unreachable!()
    };
    record.public_session_id = public.into();
    record.expiry_policy = StreamSessionExpiryPolicy::Sliding { ttl_seconds: 30 };
    record.expiry_deadline_millis = Some(40_000);
    let pending = append_pending_invocation(oplog.as_ref(), &key).await;
    append_session(
        oplog.as_ref(),
        StreamSessionRecord::Attached(StreamSessionAttachedRecord {
            format_version: 1,
            session_key: key,
            acceptance: record.acceptance(),
            attachment_id: record.attempt.attachment_id,
            attempt_id: record.attempt.attempt_id,
            epoch: 1,
            pending_invocation_oplog_index: pending,
        }),
    )
    .await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    for cold in [false, true] {
        if cold {
            service
                .stream_session_index
                .clear(&id, test_fingerprint())
                .await
                .unwrap();
        }
        let status = service
            .stream_session_index
            .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.prepared, None);
        assert_eq!(status.attachment_epoch, Some(1));
        assert_eq!(status.attachment_attached, Some(true));
    }
    append_session(oplog.as_ref(), prepared).await;
    oplog.commit(CommitLevel::Always).await.unwrap();

    append_memory_hint(oplog.as_ref()).await;
    let cut = StreamSessionRecord::ForkCut(StreamForkCutRecord {
        format_version: 1,
        request_hash: vec![1; 32],
        creation_fingerprint: AgentFingerprint(id.agent_id.as_uuid()),
        export: None,
        cut_index: oplog.current_oplog_index().await,
        revert: None,
        epoch_floor: 1,
        selected_stream_id: None,
        retained_through: None,
    });
    append_session(oplog.as_ref(), cut).await;
    oplog.commit(CommitLevel::Always).await.unwrap();

    assert_eq!(
        service
            .stream_session_index
            .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &key)
            .await
            .unwrap()
            .and_then(|status| status.public_session_id),
        Some(public.into())
    );
    let inherited = service
        .stream_session_index
        .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &key)
        .await
        .unwrap()
        .unwrap();
    assert!(inherited.first_prepared.is_some());
    assert_eq!(inherited.expiry_policy, StreamSessionExpiryPolicy::None);
    assert_eq!(inherited.expiry_deadline_millis, None);
    assert_eq!(inherited.attachment_attached, Some(false));
    service
        .stream_session_index
        .clear(&id, test_fingerprint())
        .await
        .unwrap();
    assert_eq!(
        service
            .stream_session_index
            .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &key)
            .await
            .unwrap()
            .and_then(|status| status.public_session_id),
        Some(public.into())
    );
    let rebuilt = service
        .stream_session_index
        .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &key)
        .await
        .unwrap()
        .unwrap();
    assert!(rebuilt.first_prepared.is_some());
    assert_eq!(rebuilt.expiry_policy, StreamSessionExpiryPolicy::None);
    assert_eq!(rebuilt.expiry_deadline_millis, None);
    assert_eq!(rebuilt.attachment_attached, Some(false));
}

#[test]
async fn self_revert_preserves_retained_session_status_in_warm_and_cold_indexes() {
    use golem_common::model::durable_stream::StreamForkCutRecord;
    use golem_common::model::regions::OplogRegion;

    let (service, _kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("public-binding-self-revert");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = test_invocation_id("internal".into());
    let public = "retained-public";
    let mut prepared = prepared_record(&id, &key);
    let StreamSessionRecord::Prepared(record) = &mut prepared else {
        unreachable!()
    };
    record.public_session_id = public.into();
    record.expiry_policy = StreamSessionExpiryPolicy::Sliding { ttl_seconds: 30 };
    record.expiry_deadline_millis = Some(40_000);
    append_accepted_session(oplog.as_ref(), prepared).await;
    let discarded = append_memory_hint(oplog.as_ref()).await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let retained = || async {
        let status = service
            .stream_session_index
            .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.public_session_id.as_deref(), Some(public));
        assert_eq!(status.route_scope, Some(test_route_scope()));
        assert_eq!(status.expiry_deadline_millis, Some(40_000));
        assert!(!status.expired);
    };
    retained().await;

    let region = OplogRegion {
        start: discarded,
        end: discarded,
    };
    let marker = DurableStreamOplogRecord::Session(
        None,
        Box::new(StreamSessionRecord::ForkCut(StreamForkCutRecord {
            format_version: 1,
            request_hash: vec![0; 32],
            creation_fingerprint: session_key(&id, &key).callee_fingerprint,
            export: None,
            cut_index: discarded.previous(),
            revert: Some(region.clone()),
            epoch_floor: 2,
            selected_stream_id: None,
            retained_through: None,
        })),
    )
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
    oplog.commit(CommitLevel::Always).await.unwrap();

    retained().await;
    service
        .stream_session_index
        .clear(&id, test_fingerprint())
        .await
        .unwrap();
    retained().await;
}

#[test]
async fn unreadable_stream_index_rows_are_rebuilt_from_the_oplog() {
    let (_service, kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("unreadable-index");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = session_key(&id, &test_invocation_id("cached-session".into()));
    let result = append_session(
        oplog.as_ref(),
        StreamSessionRecord::RemoteResult(StreamSessionRemoteResultRecord {
            format_version: 1,
            session_key: local_registration(&key),
            result: vec![42],
            stream_mappings: vec![],
        }),
    )
    .await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let index = independent_stream_index(kv.clone(), &oplog_service);
    let expected = index
        .lookup_control_metadata(&id, AgentMode::Durable, test_fingerprint(), &key)
        .await
        .unwrap();
    assert_eq!(expected.result_position(), Some(result));
    let namespace = StreamSessionIndexService::namespace(&id, test_fingerprint());
    let control_field = format!("control:{}", hex::encode(serialize(&key).unwrap()));
    kv.with_entity("test", "corrupt", "control")
        .set_raw(namespace.clone(), &control_field, &[255])
        .await
        .unwrap();
    let rebuilt = index
        .lookup_control_metadata(&id, AgentMode::Durable, test_fingerprint(), &key)
        .await
        .unwrap();
    assert_eq!(rebuilt.result_position(), Some(result));
    kv.with_entity("test", "corrupt", "metadata")
        .set_raw(namespace.clone(), METADATA_FIELD, &[])
        .await
        .unwrap();
    let rebuilt = index
        .lookup_control_metadata(&id, AgentMode::Durable, test_fingerprint(), &key)
        .await
        .unwrap();
    assert_eq!(rebuilt.result_position(), Some(result));

    let global = ProducerMetadataKey::Global;
    let expected = index
        .lookup_producer_metadata(
            &id,
            AgentMode::Durable,
            test_fingerprint(),
            vec![global.clone()],
        )
        .await
        .unwrap();
    let rows = kv.with_entity("test", "observe_refill", "producer");
    let original = rows
        .get_raw(namespace.clone(), &global.field().unwrap())
        .await
        .unwrap()
        .expect("the fold publishes the global producer row");
    kv.with_entity("test", "corrupt", "producer")
        .set_raw(namespace.clone(), &global.field().unwrap(), &[255])
        .await
        .unwrap();
    let rebuilt = index
        .lookup_producer_metadata(
            &id,
            AgentMode::Durable,
            test_fingerprint(),
            vec![global.clone()],
        )
        .await
        .unwrap();
    assert!(matches!(
        rebuilt.1.as_slice(),
        [Some(ProducerMetadataRow::Global { .. })]
    ));
    assert_eq!(serialize(&rebuilt).unwrap(), serialize(&expected).unwrap());
    assert_eq!(
        rows.get_raw(namespace.clone(), &global.field().unwrap())
            .await
            .unwrap(),
        Some(original.clone()),
        "the refold refills the unreadable global row in shared storage"
    );
    let malformed = serialize(&ProducerMetadataRow::Batch(result)).unwrap();
    kv.with_entity("test", "corrupt", "producer")
        .set_raw(namespace.clone(), &global.field().unwrap(), &malformed)
        .await
        .unwrap();
    let rebuilt = index
        .lookup_producer_metadata(
            &id,
            AgentMode::Durable,
            test_fingerprint(),
            vec![global.clone()],
        )
        .await
        .unwrap();
    assert!(matches!(
        rebuilt.1.as_slice(),
        [Some(ProducerMetadataRow::Global { .. })]
    ));
    assert_eq!(serialize(&rebuilt).unwrap(), serialize(&expected).unwrap());
    assert_eq!(
        rows.get_raw(namespace.clone(), &global.field().unwrap())
            .await
            .unwrap(),
        Some(original),
        "a decoded row of another variant is a cache miss and is refilled"
    );

    kv.with_entity("test", "corrupt", "producer")
        .set_raw(namespace, &global.field().unwrap(), &malformed)
        .await
        .unwrap();
    let suffix = oplog.add(OplogEntry::grow_memory(7)).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    let rebuilt = index
        .lookup_control_metadata(&id, AgentMode::Durable, test_fingerprint(), &key)
        .await
        .unwrap();
    assert_eq!(rebuilt.result_position(), Some(result));
    assert_eq!(rebuilt.covered_through(), suffix);
}

#[test]
#[test_r::timeout("30s")]
async fn cache_repair_retries_when_an_independent_writer_advances_coverage() {
    futures::stream::iter([false, true])
        .for_each(|writer_wins| async move {
            let (_service, kv, oplog_service) = service_with_oplog().await;
            let id = owned_agent("cache-repair-race");
            let oplog = create_oplog(oplog_service.as_ref(), &id).await;
            let key = session_key(&id, &test_invocation_id("cached-session".into()));
            let result = append_session(
                oplog.as_ref(),
                StreamSessionRecord::RemoteResult(StreamSessionRemoteResultRecord {
                    format_version: 1,
                    session_key: local_registration(&key),
                    result: vec![42],
                    stream_mappings: vec![],
                }),
            )
            .await;
            oplog.commit(CommitLevel::Always).await.unwrap();
            let writer = independent_stream_index(kv.clone(), &oplog_service);
            writer
                .lookup_control_metadata(&id, AgentMode::Durable, test_fingerprint(), &key)
                .await
                .unwrap();
            let namespace = StreamSessionIndexService::namespace(&id, test_fingerprint());
            let field = format!("control:{}", hex::encode(serialize(&key).unwrap()));
            kv.with_entity("test", "corrupt", "control")
                .set_raw(namespace.clone(), &field, &[255])
                .await
                .unwrap();
            let faults = KeyValueStorageFaults::default();
            let faulting = Arc::new(FaultInjectingKeyValueStorage::new(
                kv.clone(),
                faults.clone(),
            ));
            let reader = independent_stream_index(faulting, &oplog_service);
            let read_gate = faults.gate_next_pass("lookup_control");
            let gate = faults.gate_next_pass("refold_publish");
            let lookup = tokio::spawn({
                let id = id.clone();
                let key = key.clone();
                async move {
                    reader
                        .lookup_control_metadata(&id, AgentMode::Durable, test_fingerprint(), &key)
                        .await
                }
            });
            read_gate.entered().await;
            let published = oplog.add(OplogEntry::grow_memory(6)).await.unwrap();
            oplog.commit(CommitLevel::Always).await.unwrap();
            writer
                .catch_up(&id, AgentMode::Durable, test_fingerprint(), published)
                .await
                .unwrap();
            let metadata = kv.with_entity("test", "observe_coverage", "metadata");
            metadata
                .set_raw(namespace.clone(), METADATA_FIELD, &[255])
                .await
                .unwrap();
            read_gate.release();
            gate.entered().await;
            let (expected_coverage, winning_marker) = if writer_wins {
                let suffix = oplog.add(OplogEntry::grow_memory(7)).await.unwrap();
                oplog.commit(CommitLevel::Always).await.unwrap();
                writer
                    .catch_up(&id, AgentMode::Durable, test_fingerprint(), suffix)
                    .await
                    .unwrap();
                let marker = metadata
                    .get_raw(namespace.clone(), METADATA_FIELD)
                    .await
                    .unwrap();
                (suffix, marker)
            } else {
                (published, None)
            };
            gate.release();
            let rebuilt = lookup.await.unwrap().unwrap();
            assert_eq!(rebuilt.result_position(), Some(result));
            assert_eq!(rebuilt.covered_through(), expected_coverage);
            let marker = metadata
                .get_raw(namespace, METADATA_FIELD)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                decode::<Metadata>(&marker).unwrap().covered_through,
                expected_coverage
            );
            if let Some(winning_marker) = winning_marker {
                assert_eq!(marker, winning_marker);
            }
        })
        .await;
}

/// A reader refolds a corrupt control row and publishes coverage through the tail. Before it reads
/// again, an independent writer puts back an older marker whose coverage is below that refold, with
/// the row of that coverage. The older coverage is not an answer: the reader refolds again and
/// answers with the coverage of the tail.
#[test]
async fn a_reread_below_the_coverage_of_its_own_refold_refolds_again() {
    let (_service, kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("reread-below-refold");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = session_key(&id, &test_invocation_id("reread-session".into()));
    let result = append_session(
        oplog.as_ref(),
        StreamSessionRecord::RemoteResult(StreamSessionRemoteResultRecord {
            format_version: 1,
            session_key: local_registration(&key),
            result: vec![42],
            stream_mappings: vec![],
        }),
    )
    .await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let writer = independent_stream_index(kv.clone(), &oplog_service);
    let older = writer
        .lookup_control_metadata(&id, AgentMode::Durable, test_fingerprint(), &key)
        .await
        .unwrap();
    let namespace = StreamSessionIndexService::namespace(&id, test_fingerprint());
    let field = format!("control:{}", hex::encode(serialize(&key).unwrap()));
    let store = kv.with_entity("test", "older_writer", "control");
    let older_marker = store
        .get_raw(namespace.clone(), METADATA_FIELD)
        .await
        .unwrap()
        .unwrap();
    let older_row = store
        .get_raw(namespace.clone(), &field)
        .await
        .unwrap()
        .unwrap();
    let tail = oplog.add(OplogEntry::grow_memory(6)).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert!(older.covered_through() < tail);
    store
        .set_raw(namespace.clone(), &field, &[255])
        .await
        .unwrap();

    let faults = KeyValueStorageFaults::default();
    let reader = independent_stream_index(
        Arc::new(FaultInjectingKeyValueStorage::new(
            kv.clone(),
            faults.clone(),
        )),
        &oplog_service,
    );
    let refold = faults.gate_next_pass("refold_publish");
    let lookup = tokio::spawn({
        let id = id.clone();
        let key = key.clone();
        async move {
            reader
                .lookup_control_metadata(&id, AgentMode::Durable, test_fingerprint(), &key)
                .await
        }
    });
    refold.entered().await;
    let reread = faults.gate_next_pass("lookup_control");
    refold.release();
    reread.entered().await;
    store
        .set_raw(namespace.clone(), METADATA_FIELD, &older_marker)
        .await
        .unwrap();
    store.set_raw(namespace, &field, &older_row).await.unwrap();
    reread.release();

    let answered = lookup.await.unwrap().unwrap();
    assert_eq!(answered.result_position(), Some(result));
    assert_eq!(
        answered.covered_through(),
        tail,
        "the answer must hold the coverage of the reader's refold, not the older writer's"
    );
}

#[test]
async fn consumer_page_refolds_when_coverage_is_absent_or_unreadable() {
    use golem_common::base_model::durable_stream::{
        STREAM_CONSUMER_RECORD_FORMAT_VERSION, StreamConsumerItemValueRecord,
        StreamConsumerObservation, StreamOffset,
    };

    let (_service, kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("uncovered-consumer-page");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let invocation = test_invocation_id("stream".into());
    let key = session_key(&id, &invocation);
    let introduced = append_session(oplog.as_ref(), prepared_with_reader(&id, &invocation)).await;
    let reader = local_reader(introduced, 0);
    let item = append_session(
        oplog.as_ref(),
        StreamSessionRecord::ConsumerItemValue(StreamConsumerItemValueRecord {
            format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
            observation: StreamConsumerObservation::Host,
            reobserves: None,
            session_key: local_registration(&key),
            reader_id: reader,
            source_offset: StreamOffset::new(OplogIndex::INITIAL, 0),
            consumer_read_ordinal: 0,
            value: vec![42],
            packed_u8: true,
            recursive_mappings: vec![],
        }),
    )
    .await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let index = independent_stream_index(kv.clone(), &oplog_service);
    index
        .catch_up(&id, AgentMode::Durable, test_fingerprint(), item)
        .await
        .unwrap();
    let namespace = StreamSessionIndexService::namespace(&id, test_fingerprint());
    let cache = kv.with_entity("test", "corrupt", "journal");
    let page_field = format!(
        "journal:{}:{}:0",
        hex::encode(serialize(&key).unwrap()),
        hex::encode(serialize(&reader).unwrap()),
    );
    let (cache, kv, namespace, page_field, index, id, key) =
        (&cache, &kv, &namespace, &page_field, &index, &id, &key);
    futures::stream::iter([false, true])
        .for_each(|unreadable| async move {
            cache
                .set_raw(
                    namespace.clone(),
                    page_field,
                    &serialize(&vec![introduced]).unwrap(),
                )
                .await
                .unwrap();
            if unreadable {
                cache
                    .set_raw(namespace.clone(), METADATA_FIELD, &[255])
                    .await
                    .unwrap();
            } else {
                kv.with("test", "corrupt")
                    .del(namespace.clone(), METADATA_FIELD)
                    .await
                    .unwrap();
            }
            let page = index
                .read_consumer_page(id, AgentMode::Durable, test_fingerprint(), key, reader, 0)
                .await
                .unwrap();
            assert_eq!(page, vec![item]);
        })
        .await;
}

#[test]
async fn a_lookup_answers_from_coverage_that_another_writer_advanced_past_its_horizon() {
    futures::stream::iter(["lookup_resume", "read_recovery", "lookup"])
        .for_each(|label| async move {
            let (_service, kv, oplog_service) = service_with_oplog().await;
            let id = owned_agent(label);
            let oplog = create_oplog(oplog_service.as_ref(), &id).await;
            let invocation = test_invocation_id("stream".into());
            let prepared = prepared_record(&id, &invocation);
            let StreamSessionRecord::Prepared(prepared_value) = &prepared else {
                unreachable!()
            };
            let session_key = prepared_value.attempt.session_key.clone();
            let attachment_id = prepared_value.attempt.attachment_id;
            let attempt = AttemptId::fresh();
            append_session(oplog.as_ref(), prepared).await;
            let resumed = append_session(
                oplog.as_ref(),
                StreamSessionRecord::ResumeAttempt(StreamSessionResumeAttemptRecord {
                    format_version: 1,
                    session_key: invocation,
                    attempt: ResumeAttemptDescriptor {
                        format_version: 1,
                        operation: StreamResumeOperation::Takeover,
                        session_key: session_key.clone(),
                        attachment_id,
                        expected_callee_fingerprint: session_key.callee_fingerprint,
                        attempt_id: attempt,
                        expected_epoch: 1,
                        effective_identity: vec![],
                        cursors: vec![],
                        live_join_buffer_events: 1,
                    },
                    accepted_epoch: 2,
                }),
            )
            .await;
            oplog.commit(CommitLevel::Always).await.unwrap();

            let faults = KeyValueStorageFaults::default();
            let reader = independent_stream_index(
                Arc::new(FaultInjectingKeyValueStorage::new(
                    kv.clone(),
                    faults.clone(),
                )),
                &oplog_service,
            );
            let writer = independent_stream_index(kv.clone(), &oplog_service);
            let gate = faults.gate_next_pass(label);
            let lookup = tokio::spawn({
                let (id, session_key) = (id.clone(), session_key.clone());
                async move {
                    match label {
                        "lookup_resume" => reader
                            .lookup_resume_offset(
                                &id,
                                AgentMode::Durable,
                                test_fingerprint(),
                                &session_key,
                                attempt,
                            )
                            .await
                            .map(|offset| format!("{offset:?}")),
                        "read_recovery" => reader
                            .lookup_recovery_metadata(&id, AgentMode::Durable, test_fingerprint())
                            .await
                            .map(|recovery| format!("{} sessions", recovery.sessions.len())),
                        _ => reader
                            .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &invocation)
                            .await
                            .map(|status| {
                                format!(
                                    "{:?}",
                                    status.map(|status| status.first_prepared.is_some())
                                )
                            }),
                    }
                }
            });
            gate.entered().await;
            let advanced = oplog.add(OplogEntry::grow_memory(6)).await.unwrap();
            oplog.commit(CommitLevel::Always).await.unwrap();
            writer
                .catch_up(&id, AgentMode::Durable, test_fingerprint(), advanced)
                .await
                .unwrap();
            gate.release();

            let expected = match label {
                "lookup_resume" => format!("{:?}", Some(resumed)),
                "read_recovery" => "1 sessions".to_string(),
                _ => format!("{:?}", Some(true)),
            };
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(5), lookup)
                    .await
                    .unwrap_or_else(|_| panic!("{label}: the lookup must not wait again"))
                    .unwrap()
                    .unwrap_or_else(|error| panic!(
                        "{label}: coverage past the horizon must answer, not fail: {error}"
                    )),
                expected,
                "{label}"
            );
        })
        .await;
}

#[test]
async fn a_covered_consumer_page_over_its_bound_is_an_error_and_not_refolded() {
    let (_service, kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("oversized-consumer-page");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let invocation = test_invocation_id("stream".into());
    let key = session_key(&id, &invocation);
    let introduced = append_session(oplog.as_ref(), prepared_with_reader(&id, &invocation)).await;
    let reader = local_reader(introduced, 0);
    oplog.commit(CommitLevel::Always).await.unwrap();
    let index = independent_stream_index(kv.clone(), &oplog_service);
    index
        .catch_up(&id, AgentMode::Durable, test_fingerprint(), introduced)
        .await
        .unwrap();
    let namespace = StreamSessionIndexService::namespace(&id, test_fingerprint());
    let page_field = format!(
        "journal:{}:{}:0",
        hex::encode(serialize(&key).unwrap()),
        hex::encode(serialize(&reader).unwrap()),
    );
    let oversized = vec![introduced; CONSUMER_JOURNAL_INDEX_PAGE_SIZE as usize + 1];
    kv.with_entity("test", "seed", "journal")
        .set_raw(namespace, &page_field, &serialize(&oversized).unwrap())
        .await
        .unwrap();

    let error = index
        .read_consumer_page(&id, AgentMode::Durable, test_fingerprint(), &key, reader, 0)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "consumer journal index page exceeds its bound",
        "a covered page that decodes but breaks its bound must fail, not be computed again"
    );
}

#[test]
async fn covered_physical_index_resolves_evicted_session_and_definitively_misses_absent_key() {
    let (service, kv) = service().await;
    let id = owned_agent("coverage");
    let namespace = StreamSessionIndexService::namespace(&id, test_fingerprint());
    let old = test_invocation_id("evicted".into());
    let old_status = completed(2, 3);
    let metadata = Metadata {
        covered_through: OplogIndex::from_u64(300),
        ..Metadata::default()
    };
    let metadata_bytes = serialize(&metadata).unwrap();
    let status_bytes = serialize(&old_status).unwrap();
    kv.with_entity("test", "seed", "session")
        .set_many_raw(
            namespace,
            &[
                (METADATA_FIELD, metadata_bytes.as_slice()),
                (
                    StreamSessionIndexService::field(&old).as_str(),
                    status_bytes.as_slice(),
                ),
            ],
        )
        .await
        .unwrap();
    let status = AgentStatusRecord {
        oplog_idx: OplogIndex::from_u64(300),
        durable_stream_sessions: {
            let mut bounded = DurableStreamSessionIndex::default();
            bounded.insert(test_invocation_id("recent".into()), completed(290, 291));
            bounded
        },
        ..AgentStatusRecord::default()
    };

    assert_eq!(
        service
            .lookup_durable_stream_session(
                &id,
                AgentMode::Durable,
                test_fingerprint(),
                &status,
                &old
            )
            .await
            .unwrap(),
        Some(old_status)
    );
    assert_eq!(
        service
            .lookup_durable_stream_session(
                &id,
                AgentMode::Durable,
                test_fingerprint(),
                &status,
                &test_invocation_id("never-existed".into()),
            )
            .await
            .unwrap(),
        None
    );
}

#[test]
fn stream_session_index_survives_cache_and_checkpoint_binary_roundtrip() {
    let key = test_invocation_id("roundtrip".into());
    let expected = completed(7, 11);
    let mut status = AgentStatusRecord::default();
    status.durable_stream_sessions.insert(key, expected.clone());

    let bytes = serialize(&status).unwrap();
    let decoded: AgentStatusRecord = decode(&bytes).unwrap();
    assert_eq!(decoded.durable_stream_sessions.get(&key), Some(&expected));

    let mut checkpoint = decoded.clone();
    let parts = split_status(&mut checkpoint);
    let (writes, deletes) = compute_status_field_writes(None, &[], &checkpoint, &parts).unwrap();
    assert!(deletes.is_empty());
    let fields = writes.into_iter().map(|(key, value)| (key, value.into()));
    let restored = reassemble_cached_status(fields).unwrap();
    assert_eq!(restored.durable_stream_sessions.get(&key), Some(&expected));
}

#[test]
async fn physical_indexes_are_isolated_per_agent_and_clear_deletes_only_target_agent() {
    let (service, kv) = service().await;
    let first = owned_agent("first");
    let second = owned_agent("second");
    let key = test_invocation_id("same-key".into());
    for (id, finished) in [(&first, 10), (&second, 20)] {
        let namespace = StreamSessionIndexService::namespace(id, test_fingerprint());
        kv.with_entity("test", "seed", "session")
            .set_raw(
                namespace,
                &StreamSessionIndexService::field(&key),
                &serialize(&completed(finished - 1, finished)).unwrap(),
            )
            .await
            .unwrap();
    }

    service
        .stream_session_index
        .clear(&first, test_fingerprint())
        .await
        .unwrap();
    let first_keys = kv
        .with("test", "verify")
        .keys(StreamSessionIndexService::namespace(
            &first,
            test_fingerprint(),
        ))
        .await
        .unwrap();
    let second_keys = kv
        .with("test", "verify")
        .keys(StreamSessionIndexService::namespace(
            &second,
            test_fingerprint(),
        ))
        .await
        .unwrap();
    assert!(first_keys.is_empty());
    assert_eq!(second_keys, vec![StreamSessionIndexService::field(&key)]);
}

#[test]
async fn stream_projection_rows_and_delayed_publication_are_fingerprint_isolated() {
    let (_, kv) = service().await;
    let id = owned_agent("fingerprint-isolation");
    let f1 = AgentFingerprint(uuid::Uuid::from_u128(1));
    let f2 = AgentFingerprint(uuid::Uuid::from_u128(2));
    let f1_namespace = StreamSessionIndexService::namespace(&id, f1);
    let f2_namespace = StreamSessionIndexService::namespace(&id, f2);
    let fields = [
        "control:test",
        "producer:global",
        "journal:test:0:0",
        "resume:test",
        "recovery:0",
    ];
    for field in fields {
        kv.with_entity("test", "publish_f1", "stream")
            .set_raw(f1_namespace.clone(), field, b"f1")
            .await
            .unwrap();
    }
    let f2_values = kv
        .with_entity("test", "read_f2", "stream")
        .get_many_raw(
            f2_namespace.clone(),
            fields.map(str::to_string).to_vec().into(),
        )
        .await
        .unwrap();
    assert!(f2_values.into_iter().all(|value| value.is_none()));

    kv.with_entity("test", "publish_f2", "stream")
        .set_raw(f2_namespace.clone(), METADATA_FIELD, b"f2")
        .await
        .unwrap();
    kv.with_entity("test", "delayed_f1", "stream")
        .set_raw(f1_namespace, METADATA_FIELD, b"delayed-f1")
        .await
        .unwrap();
    assert_eq!(
        kv.with_entity("test", "verify_f2", "stream")
            .get_raw(f2_namespace, METADATA_FIELD)
            .await
            .unwrap()
            .as_deref(),
        Some(b"f2".as_slice())
    );
}

#[test]
async fn raw_session_cache_uses_the_oplog_owner_fingerprint_in_both_modes() {
    let (_service, kv, oplog_service) = service_with_oplog().await;
    let owner_fingerprint = AgentFingerprint(uuid::Uuid::from_u128(10));
    let callee_fingerprint = AgentFingerprint(uuid::Uuid::from_u128(20));
    assert_raw_cache_owner_fingerprint(
        oplog_service.as_ref(),
        kv.as_ref(),
        AgentMode::Durable,
        owner_fingerprint,
        callee_fingerprint,
    )
    .await;

    let indexed = Arc::new(InMemoryIndexedStorage::new());
    let blobs = Arc::new(InMemoryBlobStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed.clone(),
            blobs,
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed,
        1,
        RetryConfig::default(),
    ));
    let multilayer = Arc::new(MultiLayerOplogService::new(
        primary,
        nev![secondary],
        100,
        100,
    ));
    let ephemeral_kv = Arc::new(InMemoryKeyValueStorage::new());
    let _worker_service = DefaultWorkerService::new(
        ephemeral_kv.clone(),
        Arc::new(ShardServiceDefault::new()),
        multilayer.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    assert_raw_cache_owner_fingerprint(
        multilayer.as_ref(),
        ephemeral_kv.as_ref(),
        AgentMode::Ephemeral,
        owner_fingerprint,
        callee_fingerprint,
    )
    .await;
}

#[test]
async fn identity_resolution_finds_the_fingerprint_of_a_recreated_agent() {
    let (service, _kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("same-mode-recreation");
    let first_fingerprint = AgentFingerprint(uuid::Uuid::from_u128(101));
    let second_fingerprint = AgentFingerprint(uuid::Uuid::from_u128(102));
    let first = create_oplog_with_fingerprint(oplog_service.as_ref(), &id, first_fingerprint).await;
    first.commit(CommitLevel::Always).await.unwrap();
    drop(first);
    assert_eq!(
        service
            .resolve_agent_identity(&id)
            .await
            .unwrap()
            .unwrap()
            .fingerprint,
        first_fingerprint
    );

    oplog_service
        .delete(
            &mut oplog_service.lock_lifecycle(&id.agent_id).await,
            &id,
            AgentMode::Durable,
            crate::services::oplog::tests::TEST_FINGERPRINT,
            None,
        )
        .await
        .unwrap();
    let second =
        create_oplog_with_fingerprint(oplog_service.as_ref(), &id, second_fingerprint).await;
    second.commit(CommitLevel::Always).await.unwrap();
    drop(second);

    let identity = service.resolve_agent_identity(&id).await.unwrap().unwrap();
    assert_eq!(identity.agent_mode, AgentMode::Durable);
    assert_eq!(identity.fingerprint, second_fingerprint);
}

#[test]
async fn identity_resolution_finds_an_ephemeral_create_after_the_durable_probe() {
    let indexed = Arc::new(InMemoryIndexedStorage::new());
    let blobs = Arc::new(InMemoryBlobStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed.clone(),
            blobs,
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed,
        1,
        RetryConfig::default(),
    ));
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary,
        nev![secondary],
        100,
        100,
    ));
    let kv = Arc::new(InMemoryKeyValueStorage::new());
    let service = DefaultWorkerService::new(
        kv,
        Arc::new(ShardServiceDefault::new()),
        oplog_service.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let id = owned_agent("cross-mode-recreation");
    let current_fingerprint = AgentFingerprint(uuid::Uuid::from_u128(202));
    let oplog = create_oplog_with_identity(
        oplog_service.as_ref(),
        &id,
        AgentMode::Ephemeral,
        current_fingerprint,
    )
    .await;

    let identity = service.resolve_agent_identity(&id).await.unwrap().unwrap();
    assert_eq!(identity.agent_mode, AgentMode::Ephemeral);
    assert_eq!(identity.fingerprint, current_fingerprint);
    drop(oplog);
}

#[test]
async fn durable_identity_resolution_reads_one_create_and_writes_nothing() {
    let indexed = Arc::new(InMemoryIndexedStorage::new());
    let oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let faults = KeyValueStorageFaults::default();
    let inner_kv = Arc::new(InMemoryKeyValueStorage::new());
    let kv: Arc<dyn KeyValueStorage + Send + Sync> = Arc::new(FaultInjectingKeyValueStorage::new(
        inner_kv.clone(),
        faults.clone(),
    ));
    let service = DefaultWorkerService::new(
        kv,
        Arc::new(ShardServiceDefault::new()),
        oplog_service.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let id = owned_agent("warm-identity");
    let fingerprint = AgentFingerprint(uuid::Uuid::from_u128(301));
    let oplog = create_oplog_with_fingerprint(oplog_service.as_ref(), &id, fingerprint).await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let reads = indexed.read_count();

    let identity = service.resolve_agent_identity(&id).await.unwrap().unwrap();
    assert_eq!(identity.fingerprint, fingerprint);
    assert_eq!(indexed.read_count(), reads + 1);
    assert_eq!(
        inner_kv
            .with("test", "worker_keys")
            .keys(KeyValueStorageNamespace::Worker {
                owned_agent_id: id.clone(),
            })
            .await
            .unwrap(),
        Vec::<String>::new(),
        "a cold identity resolution writes nothing"
    );
    drop(faults);
}

#[test]
async fn identity_resolution_distinguishes_absent_and_malformed_oplogs() {
    let (service, _kv, oplog_service) = service_with_oplog().await;
    let absent = owned_agent("absent-identity");
    assert!(
        service
            .resolve_agent_identity(&absent)
            .await
            .unwrap()
            .is_none()
    );

    let malformed = owned_agent("malformed-identity");
    let metadata = agent_metadata(&malformed);
    let oplog = oplog_service
        .create_fresh(
            &mut oplog_service.lock_lifecycle(&malformed.agent_id).await,
            &malformed,
            AgentMode::Durable,
            OplogEntry::grow_memory(0),
            metadata,
            stale_status(),
            suspended_status(),
            None,
        )
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert!(service.resolve_agent_identity(&malformed).await.is_err());
}

async fn assert_raw_cache_owner_fingerprint(
    oplog_service: &dyn OplogService,
    kv: &InMemoryKeyValueStorage,
    mode: AgentMode,
    owner_fingerprint: AgentFingerprint,
    callee_fingerprint: AgentFingerprint,
) {
    let id = owned_agent(&format!("raw-owner-{mode:?}"));
    let oplog = create_oplog_with_identity(oplog_service, &id, mode, owner_fingerprint).await;
    let mut prepared = prepared_record(&id, &test_invocation_id("foreign".into()));
    let StreamSessionRecord::Prepared(value) = &mut prepared else {
        unreachable!()
    };
    value.attempt.session_key.callee_fingerprint = callee_fingerprint;
    value.attempt.expected_callee_fingerprint = callee_fingerprint;
    value.attempt.invocation.session_key.callee_fingerprint = callee_fingerprint;
    let foreign_key = value.attempt.session_key.clone();
    let prepared_index = append_session(oplog.as_ref(), prepared).await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let raw = oplog.raw_durable_stream_session_status(&foreign_key).await;
    assert_eq!(
        raw.status.unwrap().unwrap().first_prepared,
        Some(prepared_index)
    );

    assert!(
        kv.with("test", "owner_namespace")
            .exists(
                StreamSessionIndexService::namespace(&id, owner_fingerprint),
                METADATA_FIELD,
            )
            .await
            .unwrap()
    );
    assert!(
        !kv.with("test", "callee_namespace")
            .exists(
                StreamSessionIndexService::namespace(&id, callee_fingerprint),
                METADATA_FIELD,
            )
            .await
            .unwrap()
    );
}

#[test]
async fn delayed_stream_projection_cannot_overwrite_a_rebuilt_generation() {
    let (_service, inner, oplog_service) = service_with_oplog().await;
    let id = owned_agent("stream-generation-race");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = test_invocation_id("stream".into());
    append_session(oplog.as_ref(), prepared_record(&id, &key)).await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let rebuilt_horizon = oplog.current_oplog_index().await;

    let faults = KeyValueStorageFaults::default();
    let faulting: Arc<dyn KeyValueStorage + Send + Sync> = Arc::new(
        FaultInjectingKeyValueStorage::new(inner.clone(), faults.clone()),
    );
    let delayed = independent_stream_index(faulting, &oplog_service);
    let rebuilder = independent_stream_index(inner.clone(), &oplog_service);
    delayed
        .catch_up(&id, AgentMode::Durable, test_fingerprint(), rebuilt_horizon)
        .await
        .unwrap();

    append_session(
        oplog.as_ref(),
        prepared_record(&id, &test_invocation_id("concurrent-field".into())),
    )
    .await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let final_horizon = oplog.current_oplog_index().await;
    let gate = faults.gate_next_pass("advance");
    let delayed_task = tokio::spawn({
        let delayed = delayed.clone();
        let id = id.clone();
        async move {
            delayed
                .catch_up(&id, AgentMode::Durable, test_fingerprint(), final_horizon)
                .await
        }
    });
    gate.entered().await;

    rebuilder.clear(&id, test_fingerprint()).await.unwrap();
    rebuilder
        .catch_up(&id, AgentMode::Durable, test_fingerprint(), rebuilt_horizon)
        .await
        .unwrap();
    let namespace = StreamSessionIndexService::namespace(&id, test_fingerprint());
    let rebuilt: Metadata = inner
        .with_entity("test", "read_rebuilt", "metadata")
        .get(namespace.clone(), METADATA_FIELD)
        .await
        .unwrap()
        .unwrap();

    gate.release();
    delayed_task.await.unwrap().unwrap();
    let final_metadata: Metadata = inner
        .with_entity("test", "read_final", "metadata")
        .get(namespace, METADATA_FIELD)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(final_metadata.generation, rebuilt.generation);
    assert_eq!(final_metadata.covered_through, final_horizon);
}

#[test]
async fn stream_projection_clear_retries_when_a_writer_advances_its_snapshot() {
    let (_service, inner, oplog_service) = service_with_oplog().await;
    let id = owned_agent("stream-clear-race");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = test_invocation_id("stream".into());
    append_session(oplog.as_ref(), prepared_record(&id, &key)).await;
    oplog.commit(CommitLevel::Always).await.unwrap();

    let faults = KeyValueStorageFaults::default();
    let faulting: Arc<dyn KeyValueStorage + Send + Sync> = Arc::new(
        FaultInjectingKeyValueStorage::new(inner.clone(), faults.clone()),
    );
    let clearer = independent_stream_index(faulting, &oplog_service);
    let writer = independent_stream_index(inner.clone(), &oplog_service);
    let initial_horizon = oplog.current_oplog_index().await;
    writer
        .catch_up(&id, AgentMode::Durable, test_fingerprint(), initial_horizon)
        .await
        .unwrap();
    let concurrent_key = test_invocation_id("concurrent-field".into());
    append_session(oplog.as_ref(), prepared_record(&id, &concurrent_key)).await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let advanced_horizon = oplog.current_oplog_index().await;

    let gate = faults.gate_next_pass("clear");
    let clear_task = tokio::spawn({
        let clearer = clearer.clone();
        let id = id.clone();
        async move { clearer.clear(&id, test_fingerprint()).await }
    });
    gate.entered().await;
    writer
        .catch_up(
            &id,
            AgentMode::Durable,
            test_fingerprint(),
            advanced_horizon,
        )
        .await
        .unwrap();
    assert!(
        inner
            .with("test", "verify_concurrent_field")
            .exists(
                StreamSessionIndexService::namespace(&id, test_fingerprint()),
                &StreamSessionIndexService::field(&concurrent_key),
            )
            .await
            .unwrap()
    );
    gate.release();
    clear_task.await.unwrap().unwrap();

    assert!(
        inner
            .with("test", "verify_clear")
            .keys(StreamSessionIndexService::namespace(
                &id,
                test_fingerprint(),
            ))
            .await
            .unwrap()
            .is_empty()
    );
}

#[test]
#[test_r::timeout("30s")]
async fn resume_lookup_rebuilds_when_projection_disappears_after_catch_up() {
    let (_service, inner, oplog_service) = service_with_oplog().await;
    let id = owned_agent("resume-expiry-race");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = test_invocation_id("stream".into());
    let prepared = prepared_record(&id, &key);
    let StreamSessionRecord::Prepared(prepared_value) = &prepared else {
        unreachable!()
    };
    let session_key = prepared_value.attempt.session_key.clone();
    let attachment_id = prepared_value.attempt.attachment_id;
    let attempt = AttemptId::fresh();
    append_session(oplog.as_ref(), prepared).await;
    let expected = append_session(
        oplog.as_ref(),
        StreamSessionRecord::ResumeAttempt(StreamSessionResumeAttemptRecord {
            format_version: 1,
            session_key: key,
            attempt: ResumeAttemptDescriptor {
                format_version: 1,
                operation: StreamResumeOperation::Takeover,
                session_key: session_key.clone(),
                attachment_id,
                expected_callee_fingerprint: session_key.callee_fingerprint,
                attempt_id: attempt,
                expected_epoch: 1,
                effective_identity: vec![],
                cursors: vec![],
                live_join_buffer_events: 1,
            },
            accepted_epoch: 2,
        }),
    )
    .await;
    oplog.commit(CommitLevel::Always).await.unwrap();

    let faults = KeyValueStorageFaults::default();
    let faulting: Arc<dyn KeyValueStorage + Send + Sync> = Arc::new(
        FaultInjectingKeyValueStorage::new(inner.clone(), faults.clone()),
    );
    let reader = independent_stream_index(faulting, &oplog_service);
    let clearer = independent_stream_index(inner, &oplog_service);
    let gate = faults.gate_next_pass("lookup_resume");
    let lookup = tokio::spawn({
        let reader = reader.clone();
        let id = id.clone();
        let session_key = session_key.clone();
        async move {
            reader
                .lookup_resume_offset(
                    &id,
                    AgentMode::Durable,
                    test_fingerprint(),
                    &session_key,
                    attempt,
                )
                .await
        }
    });
    gate.entered().await;
    clearer.clear(&id, test_fingerprint()).await.unwrap();
    gate.release();
    assert_eq!(lookup.await.unwrap().unwrap(), Some(expected));
}

#[test]
async fn catchup_scans_multiple_chunks_and_recovers_evicted_completed_session() {
    let (service, _kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("multi-chunk");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let old = test_invocation_id("old".into());
    let old_first = append_session(oplog.as_ref(), prepared_record(&id, &old)).await;
    let old_result = oplog.add(returned_entry(old, vec![1])).await.unwrap();
    let old_finished = append_session(
        oplog.as_ref(),
        StreamSessionRecord::Finished(StreamSessionFinishedRecord {
            format_version: 1,
            session_key: StreamRegistrationInvocation::Local(old),
            result: Ok(()),
        }),
    )
    .await;
    for _ in 0..1050 {
        append_memory_hint(oplog.as_ref()).await;
    }
    let mut bounded = DurableStreamSessionIndex::default();
    for n in 0..129 {
        let key = test_invocation_id(format!("recent-{n}"));
        let prepared = append_session(oplog.as_ref(), prepared_record(&id, &key)).await;
        let finished = append_session(
            oplog.as_ref(),
            StreamSessionRecord::Finished(StreamSessionFinishedRecord {
                format_version: 1,
                session_key: StreamRegistrationInvocation::Local(key),
                result: Ok(()),
            }),
        )
        .await;
        bounded.insert(key, completed(prepared.as_u64(), finished.as_u64()));
    }
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    let horizon = oplog.current_oplog_index().await;
    assert!(horizon.as_u64() > 1024);
    assert!(bounded.iter().count() <= 128);
    let status = AgentStatusRecord {
        oplog_idx: horizon,
        durable_stream_sessions: bounded,
        ..AgentStatusRecord::default()
    };

    let actual = service
        .lookup_durable_stream_session(&id, AgentMode::Durable, test_fingerprint(), &status, &old)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actual.first_prepared, Some(old_first));
    assert_eq!(actual.prepared, Some(old_first));
    assert_eq!(actual.invocation_result, Some(old_result));
    assert_eq!(actual.finished, Some(old_finished));
    assert_eq!(actual.session_key, Some(old));
}

#[test]
async fn stream_free_results_skip_session_reads_and_control_rows_across_chunks() {
    let (_, kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("stream-free-result-index");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let session = InvocationId::new();
    append_session(oplog.as_ref(), prepared_record(&id, &session)).await;
    let scalar_session = InvocationId::new();
    append_session(oplog.as_ref(), prepared_record(&id, &scalar_session)).await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let faults = KeyValueStorageFaults::default();
    let storage = Arc::new(FaultInjectingKeyValueStorage::new(
        kv.clone(),
        faults.clone(),
    ));
    let index = independent_stream_index(storage.clone(), &oplog_service);
    index
        .catch_up(
            &id,
            AgentMode::Durable,
            test_fingerprint(),
            oplog.current_oplog_index().await,
        )
        .await
        .unwrap();
    let reads = faults.calls("read");
    let control_reads = faults.calls("read_control");
    for _ in 0..2050 {
        oplog
            .add(OplogEntry::agent_invocation_finished(
                InvocationId::new(),
                golem_common::model::oplog::FinishedResult::Payload(OplogPayload::Inline(
                    Box::new(golem_common::model::AgentInvocationResult::AgentInitialization),
                )),
                None,
                0,
                ComponentRevision::INITIAL,
                true,
            ))
            .await
            .unwrap();
    }
    let without_session = InvocationId::new();
    oplog
        .add(returned_entry(without_session, vec![19]))
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    // A fresh reader must use persisted exact membership, not the current chunk or bounded status.
    let index = independent_stream_index(storage, &oplog_service);
    index
        .catch_up(
            &id,
            AgentMode::Durable,
            test_fingerprint(),
            oplog.current_oplog_index().await,
        )
        .await
        .unwrap();
    assert_eq!(
        faults.calls("read") - reads,
        4,
        "only three chunk metadata reads and the final coverage read"
    );
    assert_eq!(faults.calls("read_control"), control_reads);
    let key = StreamRegistrationInvocation::Local(without_session).qualify(
        id.environment_id,
        &id.agent_id,
        test_fingerprint(),
    );
    assert!(
        kv.with_entity("test", "test", "control")
            .get_raw(
                StreamSessionIndexService::namespace(&id, test_fingerprint()),
                &format!("control:{}", hex::encode(serialize(&key).unwrap())),
            )
            .await
            .unwrap()
            .is_none(),
        "an early return without a session creates no control row"
    );

    let result = oplog.add(returned_entry(session, vec![23])).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    let status = index
        .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &session)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        status.invocation_result,
        Some(result),
        "membership survives intervening chunks"
    );
    let finished = oplog
        .add(OplogEntry::agent_invocation_finished(
            scalar_session,
            golem_common::model::oplog::FinishedResult::Payload(OplogPayload::Inline(Box::new(
                golem_common::model::AgentInvocationResult::AgentInitialization,
            ))),
            None,
            0,
            ComponentRevision::INITIAL,
            true,
        ))
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    let status = index
        .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &scalar_session)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.invocation_result, Some(finished));

    let namespace = StreamSessionIndexService::namespace(&id, test_fingerprint());
    let metadata: Metadata = kv
        .with_entity("test", "read", "metadata")
        .get(namespace.clone(), METADATA_FIELD)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(metadata.session_invocations, HashSet::from([session]));

    oplog
        .add(OplogEntry::agent_invocation_failed(
            None,
            session,
            golem_common::model::oplog::AgentError::InternalError("failed after return".into()),
            result,
            false,
        ))
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    let status = index
        .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &session)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.invocation_result, Some(result));
    let metadata: Metadata = kv
        .with_entity("test", "read", "metadata")
        .get(namespace.clone(), METADATA_FIELD)
        .await
        .unwrap()
        .unwrap();
    assert!(metadata.session_invocations.is_empty());

    // Input cleanup and attachment renewal after an invocation terminal must not restore membership.
    for key in [session, scalar_session] {
        append_session(oplog.as_ref(), prepared_record(&id, &key)).await;
        append_session(
            oplog.as_ref(),
            StreamSessionRecord::Finished(StreamSessionFinishedRecord {
                format_version: 1,
                session_key: StreamRegistrationInvocation::Local(key),
                result: Ok(()),
            }),
        )
        .await;
    }
    let failed_before_return = InvocationId::new();
    for n in 0..1100 {
        let key = if n == 0 {
            failed_before_return
        } else {
            InvocationId::new()
        };
        append_session(oplog.as_ref(), prepared_record(&id, &key)).await;
        oplog
            .add(if n == 0 {
                OplogEntry::agent_invocation_failed(
                    None,
                    key,
                    golem_common::model::oplog::AgentError::InternalError(
                        "failed before return".into(),
                    ),
                    OplogIndex::INITIAL,
                    false,
                )
            } else {
                OplogEntry::agent_invocation_finished(
                    key,
                    golem_common::model::oplog::FinishedResult::Payload(OplogPayload::Inline(
                        Box::new(golem_common::model::AgentInvocationResult::AgentInitialization),
                    )),
                    None,
                    0,
                    ComponentRevision::INITIAL,
                    true,
                )
            })
            .await
            .unwrap();
        append_session(
            oplog.as_ref(),
            StreamSessionRecord::Finished(StreamSessionFinishedRecord {
                format_version: 1,
                session_key: StreamRegistrationInvocation::Local(key),
                result: Ok(()),
            }),
        )
        .await;
    }
    oplog.commit(CommitLevel::Always).await.unwrap();
    index
        .catch_up(
            &id,
            AgentMode::Durable,
            test_fingerprint(),
            oplog.current_oplog_index().await,
        )
        .await
        .unwrap();
    let metadata: Metadata = kv
        .with_entity("test", "read", "metadata")
        .get(namespace, METADATA_FIELD)
        .await
        .unwrap()
        .unwrap();
    assert!(metadata.session_invocations.is_empty());
    assert_eq!(
        index
            .lookup_latest(
                &id,
                AgentMode::Durable,
                test_fingerprint(),
                &failed_before_return
            )
            .await
            .unwrap()
            .unwrap()
            .invocation_result,
        None,
        "failure removes membership without indexing a result"
    );
    for (key, expected) in [(session, result), (scalar_session, finished)] {
        assert_eq!(
            index
                .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &key)
                .await
                .unwrap()
                .unwrap()
                .invocation_result,
            Some(expected)
        );
    }

    let region = golem_common::model::regions::OplogRegion {
        start: finished,
        end: oplog.current_oplog_index().await,
    };
    let marker = DurableStreamOplogRecord::Session(
        None,
        Box::new(StreamSessionRecord::ForkCut(StreamForkCutRecord {
            format_version: 1,
            request_hash: vec![0; 32],
            creation_fingerprint: test_fingerprint(),
            export: None,
            cut_index: OplogIndex::from_u64(finished.as_u64() - 1),
            revert: Some(region.clone()),
            epoch_floor: 2,
            selected_stream_id: None,
            retained_through: None,
        })),
    )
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
    oplog.commit(CommitLevel::Always).await.unwrap();
    index
        .catch_up(
            &id,
            AgentMode::Durable,
            test_fingerprint(),
            oplog.current_oplog_index().await,
        )
        .await
        .unwrap();
    let metadata: Metadata = kv
        .with_entity("test", "read", "metadata")
        .get(
            StreamSessionIndexService::namespace(&id, test_fingerprint()),
            METADATA_FIELD,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        metadata.session_invocations,
        HashSet::from([session, scalar_session]),
        "a revert dropping both terminals reconstructs membership from retained session records"
    );
    let replacement = oplog
        .add(returned_entry(scalar_session, vec![31]))
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(
        index
            .lookup_latest(&id, AgentMode::Durable, test_fingerprint(), &scalar_session)
            .await
            .unwrap()
            .unwrap()
            .invocation_result,
        Some(replacement)
    );
}

#[test]
async fn incremental_catchup_merges_later_fields_into_old_unfinished_session() {
    let (service, _kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("incremental");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = test_invocation_id("unfinished".into());
    let first = append_session(oplog.as_ref(), prepared_record(&id, &key)).await;
    for _ in 0..130 {
        let other = test_invocation_id(InvocationId(Uuid::new_v4()).to_string());
        append_session(oplog.as_ref(), prepared_record(&id, &other)).await;
        append_session(
            oplog.as_ref(),
            StreamSessionRecord::Finished(StreamSessionFinishedRecord {
                format_version: 1,
                session_key: StreamRegistrationInvocation::Local(other),
                result: Ok(()),
            }),
        )
        .await;
    }
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    let first_horizon = oplog.current_oplog_index().await;
    let status_at_first_horizon = AgentStatusRecord {
        oplog_idx: first_horizon,
        durable_stream_sessions: {
            let mut index = DurableStreamSessionIndex::default();
            for n in 0..129 {
                index.insert(
                    test_invocation_id(format!("bounded-{n}")),
                    completed(n * 2 + 2, n * 2 + 3),
                );
            }
            index
        },
        ..AgentStatusRecord::default()
    };
    let initial = service
        .lookup_durable_stream_session(
            &id,
            AgentMode::Durable,
            test_fingerprint(),
            &status_at_first_horizon,
            &key,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(initial.first_prepared, Some(first));
    assert_eq!(initial.finished, None);

    let result = oplog.add(returned_entry(key, vec![2])).await.unwrap();
    let finished = append_session(
        oplog.as_ref(),
        StreamSessionRecord::Finished(StreamSessionFinishedRecord {
            format_version: 1,
            session_key: StreamRegistrationInvocation::Local(key),
            result: Ok(()),
        }),
    )
    .await;
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    let mut later_status = status_at_first_horizon;
    later_status.oplog_idx = finished;

    let actual = service
        .lookup_durable_stream_session(
            &id,
            AgentMode::Durable,
            test_fingerprint(),
            &later_status,
            &key,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actual.first_prepared, Some(first));
    assert_eq!(actual.prepared, Some(first));
    assert_eq!(actual.invocation_result, Some(result));
    assert_eq!(actual.finished, Some(finished));
    assert_eq!(actual.session_key, initial.session_key);
    assert_eq!(actual.prepared_attempt_id, initial.prepared_attempt_id);
}

#[test]
fn status_fold_tracks_local_lifecycle_without_retaining_caller_results() {
    use crate::worker::status::update_status_with_new_entries;
    use golem_common::model::oplog::OplogPayload;
    use std::collections::BTreeMap;

    let id = owned_agent("fold");
    let key = test_invocation_id("local".into());
    let mut status = AgentStatusRecord::default();
    let mut outgoing_session = session_key(&id, &key);
    outgoing_session.callee = crate::test_agent_id("other-callee");
    assert!(!status.has_durable_stream_history);
    status = update_status_with_new_entries(
        AgentMode::Durable,
        status,
        BTreeMap::from([(OplogIndex::INITIAL, OplogEntry::grow_memory(0))]),
        &RetryConfig::default(),
    )
    .unwrap()
    .unwrap();
    assert!(!status.has_durable_stream_history);
    status = AgentStatusRecord::default();
    let session_entry = |record| {
        OplogEntry::stream_session(
            None,
            OplogPayload::SerializedInline {
                bytes: serialize(&record).unwrap(),
                cached: None,
            },
            None,
        )
    };
    let records = [
        session_entry(StreamSessionRecord::RemoteResult(
            StreamSessionRemoteResultRecord {
                format_version: 1,
                session_key: remote_registration(&outgoing_session),
                result: vec![],
                stream_mappings: vec![],
            },
        )),
        session_entry(prepared_record(&id, &key)),
        returned_entry(key, vec![]),
        session_entry(StreamSessionRecord::Finished(StreamSessionFinishedRecord {
            format_version: 1,
            session_key: StreamRegistrationInvocation::Local(key),
            result: Ok(()),
        })),
    ];
    for (offset, entry) in records.into_iter().enumerate() {
        status = update_status_with_new_entries(
            AgentMode::Durable,
            status,
            BTreeMap::from([(OplogIndex::from_u64(offset as u64 + 1), entry)]),
            &RetryConfig::default(),
        )
        .unwrap()
        .unwrap();
        if offset == 0 {
            assert!(!status.durable_stream_sessions.has_history());
        }
        assert!(
            status.has_durable_stream_history,
            "caller-side stream records must also disable the streamless fast path"
        );
    }
    assert_eq!(status.durable_stream_sessions.iter().count(), 1);
    let actual = status.durable_stream_sessions.get(&key).unwrap();
    assert_eq!(actual.first_prepared, Some(OplogIndex::from_u64(2)));
    assert_eq!(actual.prepared, Some(OplogIndex::from_u64(2)));
    assert_eq!(actual.invocation_result, Some(OplogIndex::from_u64(3)));
    assert_eq!(actual.finished, Some(OplogIndex::from_u64(4)));
    assert_eq!(actual.session_key, Some(key));
}

#[test]
async fn raw_attachment_authority_fences_before_commit_and_survives_buffer_drain() {
    use crate::durable_host::durable_session::StreamSession;
    use crate::durable_host::durable_stream::DurableStreamStore;
    use golem_common::model::durable_stream::{
        ResumeAttemptDescriptor, StreamResumeOperation, StreamSessionAttachedRecord,
        StreamSessionDetachedRecord, StreamSessionResumeAttemptRecord,
    };

    let (_, _, oplog_service) = service_with_oplog().await;
    let id = owned_agent("raw-authority");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = test_invocation_id("stream".into());
    let prepared = prepared_record(&id, &key);
    assert!(prepared.has_supported_format());
    let StreamSessionRecord::Prepared(prepared_record) = &prepared else {
        unreachable!()
    };
    let first_attempt = prepared_record.attempt.attempt_id;
    let attachment_id = prepared_record.attempt.attachment_id;
    let session = prepared_record.attempt.session_key.clone();
    let acceptance = prepared_record.acceptance();
    append_session(oplog.as_ref(), prepared).await;
    let pending_invocation_oplog_index = append_pending_invocation(oplog.as_ref(), &key).await;
    let attached = append_session(
        oplog.as_ref(),
        StreamSessionRecord::Attached(StreamSessionAttachedRecord {
            format_version: 1,
            session_key: session.idempotency_key,
            acceptance,
            attachment_id,
            attempt_id: first_attempt,
            epoch: 1,
            pending_invocation_oplog_index,
        }),
    )
    .await;
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");

    let producer = DurableStreamStore::load(
        oplog.clone(),
        id.environment_id,
        id.agent_id,
        session.callee_fingerprint,
        None,
    )
    .await
    .unwrap();
    let old = StreamSession::new(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(session.idempotency_key),
        [],
    )
    .with_attachment(1, first_attempt);
    old.ensure_current_attachment().await.unwrap();

    let takeover_attempt = AttemptId::fresh();
    let resume = StreamSessionRecord::ResumeAttempt(StreamSessionResumeAttemptRecord {
        format_version: 1,
        session_key: session.idempotency_key,
        attempt: ResumeAttemptDescriptor {
            format_version: 1,
            operation: StreamResumeOperation::Takeover,
            session_key: session.clone(),
            attachment_id,
            expected_callee_fingerprint: session.callee_fingerprint,
            attempt_id: takeover_attempt,
            expected_epoch: 1,
            effective_identity: vec![],
            cursors: vec![],
            live_join_buffer_events: 1,
        },
        accepted_epoch: 2,
    });
    assert!(resume.has_supported_format());
    let resumed = append_session(oplog.as_ref(), resume).await;
    assert_eq!(
        oplog_service
            .get_last_index(&id, AgentMode::Durable)
            .await
            .unwrap(),
        attached
    );
    let new = StreamSession::new(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Local(session.idempotency_key),
        [],
    )
    .with_attachment(2, takeover_attempt);
    assert!(old.ensure_current_attachment().await.is_err());
    new.ensure_current_attachment().await.unwrap();

    // No Worker/status actor participates: draining the buffer must not reset raw authority
    // back to the older published status used when this oplog was constructed.
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    assert_eq!(
        oplog_service
            .get_last_index(&id, AgentMode::Durable)
            .await
            .unwrap(),
        resumed
    );
    assert!(old.ensure_current_attachment().await.is_err());
    new.ensure_current_attachment().await.unwrap();
    let raw = oplog.raw_durable_stream_session_status(&session).await;
    assert_eq!(raw.watermark, resumed);
    assert_eq!(raw.status.unwrap().unwrap().attachment_epoch, Some(2));

    append_session(
        oplog.as_ref(),
        StreamSessionRecord::Detached(StreamSessionDetachedRecord {
            format_version: 1,
            session_key: session.idempotency_key,
            attachment_id,
            owner_attempt_id: takeover_attempt,
            epoch: 2,
        }),
    )
    .await;
    assert!(new.ensure_current_attachment().await.is_err());
    let raw = oplog.raw_durable_stream_session_status(&session).await;
    assert_eq!(
        raw.status.unwrap().unwrap().attachment_attached,
        Some(false)
    );
}

#[test]
async fn raw_cold_reopen_ignores_stale_supplied_status_and_recovers_committed_resume_epoch() {
    let (_worker_service, _kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("raw-cold-reopen");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = test_invocation_id("stream".into());
    let prepared = prepared_record(&id, &key);
    let StreamSessionRecord::Prepared(value) = &prepared else {
        unreachable!()
    };
    let session_key = value.attempt.session_key.clone();
    let attachment_id = value.attempt.attachment_id;
    let first_attempt = value.attempt.attempt_id;
    append_session(oplog.as_ref(), prepared).await;
    let pending = append_pending_invocation(oplog.as_ref(), &key).await;
    append_session(
        oplog.as_ref(),
        attached_record(
            session_key.clone(),
            attachment_id,
            first_attempt,
            1,
            pending,
        ),
    )
    .await;
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");

    let resumed_attempt = AttemptId::fresh();
    let resumed = append_session(
        oplog.as_ref(),
        StreamSessionRecord::ResumeAttempt(StreamSessionResumeAttemptRecord {
            format_version: 1,
            session_key: session_key.idempotency_key,
            attempt: ResumeAttemptDescriptor {
                format_version: 1,
                operation: StreamResumeOperation::Takeover,
                session_key: session_key.clone(),
                attachment_id,
                expected_callee_fingerprint: session_key.callee_fingerprint,
                attempt_id: resumed_attempt,
                expected_epoch: 1,
                effective_identity: vec![],
                cursors: vec![],
                live_join_buffer_events: 1,
            },
            accepted_epoch: 2,
        }),
    )
    .await;
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    drop(oplog);

    let reopened = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&id.agent_id).await,
            &id,
            AgentMode::Durable,
            None,
            agent_metadata(&id),
            stale_status(),
            suspended_status(),
            None,
        )
        .await
        .unwrap();
    let raw = reopened
        .raw_durable_stream_session_status(&session_key)
        .await;
    assert_eq!(raw.watermark, resumed);
    let status = raw.status.unwrap().unwrap();
    assert_eq!(status.attachment_epoch, Some(2));
    assert_eq!(status.attachment_attempt_id, Some(resumed_attempt));
    assert_eq!(status.attachment_attached, Some(true));
}

#[test]
async fn raw_cached_lookup_observes_takeover_committed_by_another_oplog_actor() {
    let (_worker_service, _kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("raw-shared-authority");
    let first = create_oplog(oplog_service.as_ref(), &id).await;
    let key = test_invocation_id("stream".into());
    let prepared = prepared_record(&id, &key);
    let StreamSessionRecord::Prepared(value) = &prepared else {
        unreachable!()
    };
    let session_key = value.attempt.session_key.clone();
    let attachment_id = value.attempt.attachment_id;
    let first_attempt = value.attempt.attempt_id;
    append_session(first.as_ref(), prepared).await;
    let pending = append_pending_invocation(first.as_ref(), &key).await;
    append_session(
        first.as_ref(),
        attached_record(
            session_key.clone(),
            attachment_id,
            first_attempt,
            1,
            pending,
        ),
    )
    .await;
    first
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    assert_eq!(
        first
            .raw_durable_stream_session_status(&session_key)
            .await
            .status
            .unwrap()
            .unwrap()
            .attachment_epoch,
        Some(1)
    );

    let second = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&id.agent_id).await,
            &id,
            AgentMode::Durable,
            None,
            agent_metadata(&id),
            stale_status(),
            suspended_status(),
            None,
        )
        .await
        .unwrap();
    let takeover_attempt = AttemptId::fresh();
    append_session(
        second.as_ref(),
        StreamSessionRecord::ResumeAttempt(StreamSessionResumeAttemptRecord {
            format_version: 1,
            session_key: session_key.idempotency_key,
            attempt: ResumeAttemptDescriptor {
                format_version: 1,
                operation: StreamResumeOperation::Takeover,
                session_key: session_key.clone(),
                attachment_id,
                expected_callee_fingerprint: session_key.callee_fingerprint,
                attempt_id: takeover_attempt,
                expected_epoch: 1,
                effective_identity: vec![],
                cursors: vec![],
                live_join_buffer_events: 1,
            },
            accepted_epoch: 2,
        }),
    )
    .await;
    second
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");

    let observed = first
        .raw_durable_stream_session_status(&session_key)
        .await
        .status
        .unwrap()
        .unwrap();
    assert_eq!(observed.attachment_epoch, Some(2));
    assert_eq!(observed.attachment_attempt_id, Some(takeover_attempt));
}

#[test]
async fn raw_cache_eviction_recovers_finished_session_and_folds_buffered_then_committed_detach() {
    let (_worker_service, _kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("raw-cache-eviction");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let old_key = test_invocation_id("old".into());
    let prepared = prepared_record(&id, &old_key);
    let StreamSessionRecord::Prepared(value) = &prepared else {
        unreachable!()
    };
    let session_key = value.attempt.session_key.clone();
    let attachment_id = value.attempt.attachment_id;
    let attempt_id = value.attempt.attempt_id;
    append_session(oplog.as_ref(), prepared).await;
    let pending = append_pending_invocation(oplog.as_ref(), &old_key).await;
    append_session(
        oplog.as_ref(),
        attached_record(session_key.clone(), attachment_id, attempt_id, 1, pending),
    )
    .await;
    append_session(
        oplog.as_ref(),
        StreamSessionRecord::Finished(StreamSessionFinishedRecord {
            format_version: 1,
            session_key: local_registration(&session_key),
            result: Ok(()),
        }),
    )
    .await;
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    assert!(
        oplog
            .raw_durable_stream_session_status(&session_key)
            .await
            .status
            .unwrap()
            .is_some()
    );

    for n in 0..129 {
        let other = self::session_key(&id, &test_invocation_id(format!("evict-{n}")));
        assert!(
            oplog
                .raw_durable_stream_session_status(&other)
                .await
                .status
                .unwrap()
                .is_none()
        );
    }

    let detached = append_session(
        oplog.as_ref(),
        detached_record(session_key.clone(), attachment_id, attempt_id, 1),
    )
    .await;
    let buffered = oplog.raw_durable_stream_session_status(&session_key).await;
    assert_eq!(buffered.watermark, detached);
    let buffered = buffered.status.unwrap().unwrap();
    assert!(
        buffered.finished.is_some(),
        "evicted committed history was lost"
    );
    assert_eq!(buffered.attachment_attached, Some(false));

    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    let committed = oplog
        .raw_durable_stream_session_status(&session_key)
        .await
        .status
        .unwrap()
        .unwrap();
    assert!(committed.finished.is_some());
    assert_eq!(committed.attachment_attached, Some(false));
}

#[test]
async fn persisted_exact_horizon_rejects_newer_index_and_offsets_hide_newer_attachment() {
    let (service, _kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("persisted-horizon");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = test_invocation_id("stream".into());
    let prepared = prepared_record(&id, &key);
    let StreamSessionRecord::Prepared(value) = &prepared else {
        unreachable!()
    };
    let session_key = value.attempt.session_key.clone();
    let attachment_id = value.attempt.attachment_id;
    let attempt_id = value.attempt.attempt_id;
    let prepared_idx = append_session(oplog.as_ref(), prepared).await;
    let attached_idx = append_session(
        oplog.as_ref(),
        attached_record(
            session_key,
            attachment_id,
            attempt_id,
            1,
            OplogIndex::INITIAL,
        ),
    )
    .await;
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    service
        .stream_session_index
        .catch_up(&id, AgentMode::Durable, test_fingerprint(), attached_idx)
        .await
        .unwrap();

    let error = service
        .stream_session_index
        .lookup_persisted(
            &id,
            AgentMode::Durable,
            test_fingerprint(),
            prepared_idx,
            &key,
        )
        .await
        .unwrap_err();
    assert!(error.contains("newer than the requested horizon"));
    let offsets = service
        .stream_session_index
        .lookup_persisted_offsets(
            &id,
            AgentMode::Durable,
            test_fingerprint(),
            prepared_idx,
            &key,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(offsets.prepared, Some(prepared_idx));
    assert_eq!(offsets.session_key, None);
    assert_eq!(offsets.prepared_attempt_id, None);
    assert_eq!(offsets.initial_attachment_epoch, None);
    assert_eq!(offsets.initial_attachment_attempt_id, None);
    assert_eq!(offsets.initial_pending_invocation_oplog_index, None);
    assert_eq!(offsets.attachment_epoch, None);
    assert_eq!(offsets.attachment_attempt_id, None);
    assert_eq!(offsets.attachment_attached, None);
    assert_eq!(offsets.lifecycle_error, None);
}

#[test]
async fn raw_lookup_catches_up_archived_history_after_full_multilayer_reopen() {
    let indexed = Arc::new(InMemoryIndexedStorage::new());
    let blobs = Arc::new(InMemoryBlobStorage::new());
    let kv = Arc::new(InMemoryKeyValueStorage::new());
    let id = owned_agent("raw-archived-reopen");

    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed.clone(),
            blobs.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed.clone(),
        1,
        RetryConfig::default(),
    ));
    let tertiary: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed.clone(),
        2,
        RetryConfig::default(),
    ));
    let multilayer = Arc::new(MultiLayerOplogService::new(
        primary,
        nev![secondary, tertiary],
        100,
        100,
    ));
    let worker_service = DefaultWorkerService::new(
        kv.clone(),
        Arc::new(ShardServiceDefault::new()),
        multilayer.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let oplog = create_oplog(multilayer.as_ref(), &id).await;
    let key = test_invocation_id("archived".into());
    let prepared = prepared_record(&id, &key);
    let session_key = session_key(&id, &key);
    let prepared_idx = append_session(oplog.as_ref(), prepared).await;
    let finished_idx = append_session(
        oplog.as_ref(),
        StreamSessionRecord::Finished(StreamSessionFinishedRecord {
            format_version: 1,
            session_key: local_registration(&session_key),
            result: Ok(()),
        }),
    )
    .await;
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    assert_eq!(
        MultiLayerOplog::try_archive_blocking(&oplog).await,
        Ok(Some(true))
    );
    assert_eq!(
        MultiLayerOplog::try_archive_blocking(&oplog).await,
        Ok(Some(false))
    );
    drop(oplog);
    drop(worker_service);
    drop(multilayer);

    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed.clone(),
            blobs,
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed.clone(),
        1,
        RetryConfig::default(),
    ));
    let tertiary: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed,
        2,
        RetryConfig::default(),
    ));
    let reopened_service = Arc::new(MultiLayerOplogService::new(
        primary,
        nev![secondary, tertiary],
        100,
        100,
    ));
    let _worker_service = DefaultWorkerService::new(
        kv,
        Arc::new(ShardServiceDefault::new()),
        reopened_service.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let reopened = reopened_service
        .open(
            &mut reopened_service.lock_lifecycle(&id.agent_id).await,
            &id,
            AgentMode::Durable,
            None,
            agent_metadata(&id),
            stale_status(),
            suspended_status(),
            None,
        )
        .await
        .unwrap();
    let raw = reopened
        .raw_durable_stream_session_status(&session_key)
        .await;
    assert_eq!(raw.watermark, finished_idx);
    let status = raw.status.unwrap().unwrap();
    assert_eq!(status.first_prepared, Some(prepared_idx));
    assert_eq!(status.finished, Some(finished_idx));
    assert_eq!(status.session_key, Some(session_key.idempotency_key));
}

#[test]
async fn indexed_raw_authority_cold_and_warm_lookups_do_not_read_oplog_history() {
    use crate::services::oplog::tests::ReadCountingIndexedStorage;

    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let oplog_service = Arc::new(
        PrimaryOplogService::new(
            storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            10000,
            10000,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let service = DefaultWorkerService::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        Arc::new(ShardServiceDefault::new()),
        oplog_service.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let id = owned_agent("raw-indexed-reads");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = test_invocation_id("session".into());
    let prepared = prepared_record(&id, &key);
    let StreamSessionRecord::Prepared(value) = &prepared else {
        unreachable!()
    };
    let session = value.attempt.session_key.clone();
    let attachment = value.attempt.attachment_id;
    let attempt = value.attempt.attempt_id;
    append_session(oplog.as_ref(), prepared).await;
    let pending = append_pending_invocation(oplog.as_ref(), &key).await;
    append_session(
        oplog.as_ref(),
        attached_record(session.clone(), attachment, attempt, 1, pending),
    )
    .await;
    for _ in 0..2048 {
        append_memory_hint(oplog.as_ref()).await;
    }
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    let horizon = oplog.current_oplog_index().await;
    service
        .stream_session_index
        .catch_up(&id, AgentMode::Durable, test_fingerprint(), horizon)
        .await
        .unwrap();
    drop(oplog);
    let reopened = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&id.agent_id).await,
            &id,
            AgentMode::Durable,
            None,
            agent_metadata(&id),
            stale_status(),
            suspended_status(),
            None,
        )
        .await
        .unwrap();
    storage.reset();
    assert_eq!(
        reopened
            .raw_durable_stream_session_status(&session)
            .await
            .status
            .unwrap()
            .unwrap()
            .attachment_epoch,
        Some(1)
    );
    assert_eq!(
        storage.reads(),
        0,
        "cold authority must use the known owner fingerprint and persisted projection"
    );
    append_session(
        reopened.as_ref(),
        detached_record(session.clone(), attachment, attempt, 1),
    )
    .await;
    for _ in 0..20 {
        assert_eq!(
            reopened
                .raw_durable_stream_session_status(&session)
                .await
                .status
                .unwrap()
                .unwrap()
                .attachment_attached,
            Some(false)
        );
    }
    assert_eq!(
        storage.reads(),
        0,
        "warm authority must fold raw appends without storage reads"
    );
}

#[test]
async fn raw_authority_preserves_history_and_buffer_read_errors() {
    use crate::durable_host::durable_stream::SessionError;
    use crate::services::oplog::tests::ReadCountingIndexedStorage;
    use crate::services::oplog::{OplogReadError, OplogReadSource};
    use crate::storage::indexed::IndexedStorageError;

    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = Arc::new(
        PrimaryOplogService::new(
            storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            10000,
            10000,
            100,
            32,
            RetryConfig {
                max_attempts: 2,
                min_delay: std::time::Duration::ZERO,
                max_delay: std::time::Duration::ZERO,
                ..Default::default()
            },
        )
        .await,
    );
    let _worker_service = DefaultWorkerService::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        Arc::new(ShardServiceDefault::new()),
        service.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let id = owned_agent("raw-authority-read-failure");
    let oplog = create_oplog(service.as_ref(), &id).await;
    let key = test_invocation_id("session".into());
    let session = session_key(&id, &key);
    let prepared = append_session(oplog.as_ref(), prepared_record(&id, &key)).await;
    oplog.commit(CommitLevel::Always).await.unwrap();

    storage.set_read_error(Some(IndexedStorageError::Transient(
        "read unavailable".into(),
    )));
    let result = oplog.raw_durable_stream_session_status(&session).await;
    assert!(matches!(result.status, Err(SessionError::Unreadable(error))
        if error.agent_id == id.agent_id && error.is_transient()));

    storage.set_read_error(Some(IndexedStorageError::Other("read refused".into())));
    let result = oplog.raw_durable_stream_session_status(&session).await;
    assert!(matches!(result.status, Err(SessionError::Unreadable(error))
        if error.agent_id == id.agent_id && !error.is_transient()));
    assert_eq!(
        oplog.current_oplog_index().await,
        prepared,
        "a failed history read appends nothing"
    );

    storage.set_read_error(None);
    let result = oplog.raw_durable_stream_session_status(&session).await;
    assert_eq!(
        result.status.unwrap().unwrap().first_prepared,
        Some(prepared)
    );
    assert_eq!(oplog.current_oplog_index().await, prepared);

    let mut bytes = vec![255];
    bytes.extend_from_slice(b"private payload");
    let broken_index = oplog
        .add(OplogEntry::stream_session(
            None,
            OplogPayload::SerializedInline {
                bytes,
                cached: None,
            },
            None,
        ))
        .await
        .unwrap();
    let result = oplog.raw_durable_stream_session_status(&session).await;
    let Err(SessionError::Unreadable(error)) = result.status else {
        panic!("buffer decode failure must remain an unreadable oplog");
    };
    assert_eq!(error.agent_id, id.agent_id);
    let OplogReadError::Corruption { source, detail } = error.error else {
        panic!("buffer decode failure must be permanent");
    };
    assert_eq!(source, OplogReadSource::Other("stream session buffer"));
    assert_eq!(
        detail,
        format!(
            "cannot decode stream session record at oplog index {broken_index}: unknown serialization version: 255"
        )
    );
    assert_eq!(
        oplog.current_oplog_index().await,
        broken_index,
        "a failed buffer read appends nothing"
    );
}

#[test]
async fn raw_authority_ignores_foreign_results_sharing_an_idempotency_key() {
    let (_worker_service, _kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("raw-shared-idempotency-key");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let idempotency_key = test_invocation_id("shared".into());
    let first = prepared_record(&id, &idempotency_key);
    let StreamSessionRecord::Prepared(first_value) = &first else {
        unreachable!()
    };
    let first_key = first_value.attempt.session_key.clone();
    let remote = owned_agent("remote-callee");
    let second_key = session_key(&remote, &idempotency_key);
    let second = StreamSessionRecord::RemoteResult(StreamSessionRemoteResultRecord {
        format_version: 1,
        session_key: remote_registration(&second_key),
        result: vec![],
        stream_mappings: vec![],
    });
    assert!(first.has_supported_format());
    assert!(second.has_supported_format());
    assert_ne!(first_key, second_key);

    append_session(oplog.as_ref(), second.clone()).await;
    append_session(oplog.as_ref(), first).await;
    append_session(oplog.as_ref(), second).await;
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");

    assert!(
        oplog
            .raw_durable_stream_session_status(&first_key)
            .await
            .status
            .unwrap()
            .is_some()
    );
    assert!(
        oplog
            .raw_durable_stream_session_status(&second_key)
            .await
            .status
            .unwrap()
            .is_none(),
        "a caller-side result must not establish local session authority"
    );
    for (reference, expected) in [
        (
            StreamRegistrationInvocation::Remote(first_key.clone()),
            false,
        ),
        (StreamRegistrationInvocation::Local(idempotency_key), true),
    ] {
        append_session(
            oplog.as_ref(),
            StreamSessionRecord::CancelRequested(
                golem_common::model::durable_stream::StreamSessionCancelRequestedRecord {
                    format_version: 1,
                    session_key: reference,
                },
            ),
        )
        .await;
        for committed in [false, true] {
            if committed {
                oplog.commit(CommitLevel::Always).await.unwrap();
            }
            let status = oplog
                .raw_durable_stream_session_status(&first_key)
                .await
                .status
                .unwrap()
                .unwrap();
            assert_eq!(status.cancellation_requested, expected);
            assert!(
                oplog
                    .raw_durable_stream_session_status(&second_key)
                    .await
                    .status
                    .unwrap()
                    .is_none()
            );
        }
    }
}

/// Stores `chunk` as the chunk ending at `last_idx` of the compressed archive level 1 of the agent.
async fn store_archived_chunk(
    storage: &InMemoryIndexedStorage,
    id: &OwnedAgentId,
    last_idx: u64,
    chunk: &crate::services::oplog::CompressedOplogChunk,
) {
    crate::storage::indexed::IndexedStorageLabelledApi::with_entity(
        storage,
        "compressed_oplog",
        "append",
        "compressed_entry",
    )
    .append(
        crate::storage::indexed::IndexedStorageNamespace::CompressedOpLog {
            owned_agent_id: id.clone(),
            agent_mode: AgentMode::Durable,
            level: 1,
        },
        &id.storage_key(),
        last_idx,
        chunk,
        None,
    )
    .await
    .unwrap();
}

/// An agent whose `Create` reads, but whose later archived chunk does not decode: rebuilding its
/// stream session index fails with the unreadable oplog itself, not with its text, so the start
/// and the shard-assignment recovery can fail and skip that agent alone.
#[test]
async fn a_stream_index_rebuild_over_an_undecodable_later_chunk_keeps_the_unreadable_oplog() {
    use crate::services::oplog::CompressedOplogChunk;

    let indexed = Arc::new(InMemoryIndexedStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let archive: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed.clone(),
        1,
        RetryConfig::default(),
    ));
    let oplog: Arc<dyn OplogService> =
        Arc::new(MultiLayerOplogService::new(primary, nev![archive], 10, 10));
    let id = owned_agent("unreadable-later-chunk");
    let create = create_entry(
        &id,
        AgentMode::Durable,
        AccountId::new(),
        test_fingerprint(),
    );
    store_archived_chunk(
        &indexed,
        &id,
        1,
        &CompressedOplogChunk::compress(vec![create]).unwrap(),
    )
    .await;
    let later = vec![
        OplogEntry::recovery_succeeded(),
        OplogEntry::recovery_succeeded(),
    ];
    let encoded = golem_common::serialization::serialize(&later).unwrap();
    store_archived_chunk(
        &indexed,
        &id,
        3,
        &CompressedOplogChunk {
            count: 2,
            compressed_data: zstd::encode_all(&encoded[..encoded.len() / 2], 0).unwrap(),
            pin: 0,
        },
    )
    .await;
    let service = Arc::new(DefaultWorkerService::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        Arc::new(ShardServiceDefault::new()),
        oplog.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    ));

    let error = service
        .lookup_durable_stream_producer_metadata(
            &id,
            AgentMode::Durable,
            test_fingerprint(),
            vec![ProducerMetadataKey::Global],
        )
        .await
        .err()
        .expect("the rebuild over an undecodable chunk must fail");

    let SessionError::Unreadable(unreadable) = &error else {
        panic!("the unreadable oplog lost its type: {error:?}");
    };
    assert_eq!(unreadable.agent_id, id.agent_id);
    assert!(
        matches!(
            WorkerExecutorError::from(unreadable.clone()),
            WorkerExecutorError::OplogFailed { failure: OplogFailure::Failed { details }, .. }
                if details.contains("archive layer 1") && details.contains("ending at 3")
        ),
        "{error}"
    );

    // The producer load of the agent start reaches the same rebuild and reports it as the failure
    // of that agent, which the start and the shard-assignment recovery skip.
    let metadata = agent_metadata_with_identity(&id, AgentMode::Durable, test_fingerprint());
    let opened = oplog
        .open(
            &mut oplog.lock_lifecycle(&id.agent_id).await,
            &id,
            AgentMode::Durable,
            None,
            metadata,
            stale_status(),
            suspended_status(),
            None,
        )
        .await
        .expect("the open reads only the last index");
    let commit: crate::durable_host::durable_stream::DurableStreamCommit =
        Arc::new(|_| Box::pin(async {}));
    let producer =
        crate::durable_host::durable_stream::DurableStreamStore::load_indexed_with_commit(
            opened,
            id.clone(),
            test_fingerprint(),
            None,
            commit,
            service,
            AgentMode::Durable,
        )
        .await
        .err()
        .expect("the producer load over an undecodable chunk must fail")
        .into_worker_executor_error(WorkerExecutorError::runtime);
    assert!(
        matches!(&producer, WorkerExecutorError::OplogFailed { agent_id, failure: OplogFailure::Failed { details } }
            if agent_id == &id.agent_id && details.contains("archive layer 1")),
        "{producer:?}"
    );
}

/// A multilayer oplog service over one in-memory indexed storage, with one compressed archive
/// layer, and a worker service over it that finds every component.
async fn archived_services() -> (
    Arc<InMemoryIndexedStorage>,
    Arc<dyn OplogService>,
    Arc<DefaultWorkerService>,
) {
    let indexed = Arc::new(InMemoryIndexedStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let archive: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed.clone(),
        1,
        RetryConfig::default(),
    ));
    let oplog: Arc<dyn OplogService> =
        Arc::new(MultiLayerOplogService::new(primary, nev![archive], 10, 10));
    let service = Arc::new(DefaultWorkerService::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        Arc::new(ShardServiceDefault::new()),
        oplog.clone(),
        Arc::new(super::tests::IndexTestComponentService),
        Arc::new(GolemConfig::default()),
    ));
    (indexed, oplog, service)
}

/// Stores `entries` of the agent as an archived chunk ending at `last_idx` whose data does not
/// decode.
async fn store_undecodable_chunk(
    storage: &InMemoryIndexedStorage,
    id: &OwnedAgentId,
    last_idx: u64,
    entries: Vec<OplogEntry>,
) {
    let count = entries.len() as u64;
    let encoded = golem_common::serialization::serialize(&entries).unwrap();
    store_archived_chunk(
        storage,
        id,
        last_idx,
        &crate::services::oplog::CompressedOplogChunk {
            count,
            compressed_data: zstd::encode_all(&encoded[..encoded.len() / 2], 0).unwrap(),
            pin: 0,
        },
    )
    .await;
}

/// Stores an agent whose `Create` reads from the archive, but whose later archived chunk, ending
/// at index 3, does not decode.
async fn store_agent_with_undecodable_later_chunk(
    storage: &InMemoryIndexedStorage,
    id: &OwnedAgentId,
) {
    let create = create_entry(id, AgentMode::Durable, AccountId::new(), test_fingerprint());
    store_archived_chunk(
        storage,
        id,
        1,
        &crate::services::oplog::CompressedOplogChunk::compress(vec![create]).unwrap(),
    )
    .await;
    store_undecodable_chunk(
        storage,
        id,
        3,
        vec![
            OplogEntry::recovery_succeeded(),
            OplogEntry::recovery_succeeded(),
        ],
    )
    .await;
}

/// A cached status write whose index catch-up meets an oplog that does not read for good fails
/// with `OplogFailed`, which callers skip or fail the agent with, not with a runtime error that
/// fails every agent of the shard assignment. This holds for the invocation-result index and for
/// the stream session index.
#[test]
async fn a_cached_status_write_over_an_undecodable_chunk_keeps_the_oplog_failure() {
    let (indexed, _oplog, service) = archived_services().await;
    let id = owned_agent("status-cache-undecodable");
    store_agent_with_undecodable_later_chunk(&indexed, &id).await;

    for has_durable_stream_history in [false, true] {
        let status = AgentStatusRecord {
            oplog_idx: OplogIndex::from_u64(3),
            agent_mode: AgentMode::Durable,
            has_durable_stream_history,
            ..Default::default()
        };
        let error = service
            .write_cached_status(&id, test_fingerprint(), None, status)
            .await
            .expect_err("the catch-up over an undecodable chunk must fail");
        assert!(
            matches!(&error, WorkerExecutorError::OplogFailed { agent_id, failure: OplogFailure::Failed { details } }
                if agent_id == &id.agent_id && details.contains("archive layer 1")),
            "stream history {has_durable_stream_history}: {error:?}"
        );
    }
}

/// An agent whose `Create` does not read is left out of the listing, and an agent whose status
/// does not fold is listed as failed in a precise listing. Every other agent of the component is
/// listed.
#[test]
async fn a_listing_skips_or_fails_only_the_agents_whose_oplog_does_not_read() {
    use crate::services::worker_enumeration::{
        DefaultWorkerEnumerationService, WorkerEnumerationService,
    };
    use golem_common::model::AgentStatus;

    let (indexed, oplog, service) = archived_services().await;
    let environment_id = EnvironmentId::new();
    let agent = |name: &str| OwnedAgentId::new(environment_id, &crate::test_agent_id(name));
    let healthy = agent("healthy");
    let unreadable_create = agent("unreadable-create");
    let unreadable_status = agent("unreadable-status");
    create_oplog(oplog.as_ref(), &healthy).await;
    store_undecodable_chunk(
        &indexed,
        &unreadable_create,
        1,
        vec![create_entry(
            &unreadable_create,
            AgentMode::Durable,
            AccountId::new(),
            test_fingerprint(),
        )],
    )
    .await;
    store_agent_with_undecodable_later_chunk(&indexed, &unreadable_status).await;
    let enumeration = DefaultWorkerEnumerationService::new(
        service,
        oplog,
        Arc::new(super::tests::IndexTestComponentService),
        Arc::new(GolemConfig::default()),
    );

    for precise in [false, true] {
        let mut listed = Vec::new();
        let mut cursor = Some(golem_common::model::ScanCursor::default());
        while let Some(current) = cursor {
            let page = enumeration
                .get(
                    &environment_id,
                    golem_common::model::type_id::TypeId::try_from(7u32).unwrap(),
                    None,
                    current,
                    100,
                    precise,
                    None,
                )
                .await
                .expect("one agent's unreadable oplog must not fail the listing");
            listed.extend(page.agents);
            cursor = page.cursor;
        }
        let mut listed_ids = listed
            .iter()
            .map(|metadata| metadata.agent_id)
            .collect::<Vec<_>>();
        listed_ids.sort();
        let mut expected_ids = vec![healthy.agent_id, unreadable_status.agent_id];
        expected_ids.sort();
        assert_eq!(listed_ids, expected_ids, "precise {precise}");
        let status = listed
            .iter()
            .find(|metadata| metadata.agent_id == unreadable_status.agent_id)
            .unwrap()
            .last_known_status
            .status;
        if precise {
            assert_eq!(status, AgentStatus::Failed);
        }
    }
}

fn test_invocation_id(value: String) -> InvocationId {
    InvocationId(Uuid::new_v5(&Uuid::NAMESPACE_OID, value.as_bytes()))
}

/// A pending invocation that a later catch-up folds applies to the session status that an earlier
/// catch-up stored in the index.
#[test]
async fn a_later_pending_invocation_applies_to_the_stored_session_status() {
    let (service, _kv, oplog_service) = service_with_oplog().await;
    let id = owned_agent("stored-pending");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let key = test_invocation_id("stored-pending".into());
    let first = append_session(oplog.as_ref(), prepared_record(&id, &key)).await;
    futures::stream::iter(0..130)
        .for_each(|_| async {
            let other = test_invocation_id(InvocationId(Uuid::new_v4()).to_string());
            append_session(oplog.as_ref(), prepared_record(&id, &other)).await;
            append_session(
                oplog.as_ref(),
                StreamSessionRecord::Finished(StreamSessionFinishedRecord {
                    format_version: 1,
                    session_key: StreamRegistrationInvocation::Local(other),
                    result: Ok(()),
                }),
            )
            .await;
        })
        .await;
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    let mut status = AgentStatusRecord {
        oplog_idx: oplog.current_oplog_index().await,
        durable_stream_sessions: (0..129).fold(
            DurableStreamSessionIndex::default(),
            |mut index, n| {
                index.insert(
                    test_invocation_id(format!("bounded-{n}")),
                    completed(n * 2 + 2, n * 2 + 3),
                );
                index
            },
        ),
        ..AgentStatusRecord::default()
    };
    let initial = service
        .lookup_durable_stream_session(&id, AgentMode::Durable, test_fingerprint(), &status, &key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(initial.first_prepared, Some(first));
    assert_eq!(initial.validated_initial_pending_invocation, None);

    let pending = append_pending_invocation(oplog.as_ref(), &key).await;
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    status.oplog_idx = pending;

    let actual = service
        .lookup_durable_stream_session(&id, AgentMode::Durable, test_fingerprint(), &status, &key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actual.first_prepared, Some(first));
    assert_eq!(actual.validated_initial_pending_invocation, Some(pending));
}

/// A catch-up whose projection read of the index storage gets no answer returns that read error
/// when the coverage marker is still the one it folded from: it does not fold the same range
/// again. When an independent writer published the range while the read waited, the marker is
/// another one, and the catch-up reads it again instead of returning the error.
#[test]
async fn a_failed_projection_read_ends_the_catch_up_only_while_the_marker_is_unchanged() {
    use crate::durable_host::durable_stream::SessionError;
    use crate::storage::keyvalue::KeyValueStorageError;

    let unanswered = || KeyValueStorageError::Transient("index row read timed out".into());
    let outcomes = futures::stream::iter([false, true])
        .then(|marker_changes| async move {
            let (_service, kv, oplog_service) = service_with_oplog().await;
            let id = owned_agent(if marker_changes {
                "projection-read-marker-changes"
            } else {
                "projection-read-marker-unchanged"
            });
            let oplog = create_oplog(oplog_service.as_ref(), &id).await;
            let key = test_invocation_id("projection-read".into());
            append_session(oplog.as_ref(), prepared_record(&id, &key)).await;
            oplog.commit(CommitLevel::Always).await.unwrap();
            let horizon = oplog.current_oplog_index().await;
            let faults = KeyValueStorageFaults::default();
            let reader = independent_stream_index(
                Arc::new(FaultInjectingKeyValueStorage::new(
                    kv.clone(),
                    faults.clone(),
                )),
                &oplog_service,
            );
            let caught_up = if marker_changes {
                let gate = faults.gate_next("read_control", unanswered());
                let catch_up = tokio::spawn({
                    let id = id.clone();
                    async move {
                        reader
                            .catch_up(&id, AgentMode::Durable, test_fingerprint(), horizon)
                            .await
                    }
                });
                gate.entered().await;
                independent_stream_index(kv.clone(), &oplog_service)
                    .catch_up(&id, AgentMode::Durable, test_fingerprint(), horizon)
                    .await
                    .unwrap();
                gate.release();
                catch_up.await.unwrap()
            } else {
                faults.fail("read_control", 1, unanswered());
                reader
                    .catch_up(&id, AgentMode::Durable, test_fingerprint(), horizon)
                    .await
            };
            (marker_changes, id, caught_up, faults.calls("read_control"))
        })
        .collect::<Vec<_>>()
        .await;
    outcomes
        .into_iter()
        .for_each(|(marker_changes, id, caught_up, reads)| {
            if marker_changes {
                assert!(
                    caught_up.is_ok(),
                    "a changed marker is read again: {caught_up:?}"
                );
            } else {
                assert!(
                    matches!(&caught_up, Err(SessionError::Unreadable(unreadable))
                        if unreadable.agent_id == id.agent_id && unreadable.is_transient()),
                    "the unanswered read is the error of the catch-up: {caught_up:?}"
                );
                assert_eq!(reads, 1, "the catch-up must not fold the same range again");
            }
        });
}

/// A write of the index that the storage does not answer is a temporary failure of the agent's
/// oplog: a start that needs the index does not blame the history or its snapshot. A write that the
/// storage refuses is an ordinary failure, because it can fail each time. In both cases the next
/// catch-up publishes the index when the storage takes the write.
#[test]
async fn a_failed_publication_is_temporary_unless_the_storage_refuses_it() {
    use crate::durable_host::durable_stream::SessionError;
    use crate::storage::keyvalue::KeyValueStorageError;

    let unanswered = || KeyValueStorageError::Transient("index write timed out".into());
    let not_attempted = || KeyValueStorageError::NotAttempted("no connection".into());
    let refused = || KeyValueStorageError::Other("permission denied".into());
    for (label, error, temporary) in [
        ("initialize", unanswered(), true),
        ("advance", unanswered(), true),
        ("initialize", not_attempted(), true),
        ("advance", not_attempted(), true),
        ("initialize", refused(), false),
        ("advance", refused(), false),
    ] {
        let (_service, kv, oplog_service) = service_with_oplog().await;
        let id = owned_agent(label);
        let oplog = create_oplog(oplog_service.as_ref(), &id).await;
        let key = test_invocation_id("publication".into());
        append_session(oplog.as_ref(), prepared_record(&id, &key)).await;
        oplog.commit(CommitLevel::Always).await.unwrap();
        let horizon = oplog.current_oplog_index().await;
        let faults = KeyValueStorageFaults::default();
        let index = independent_stream_index(
            Arc::new(FaultInjectingKeyValueStorage::new(kv, faults.clone())),
            &oplog_service,
        );
        faults.fail(label, 1, error.clone());

        let failed = index
            .catch_up(&id, AgentMode::Durable, test_fingerprint(), horizon)
            .await;
        assert!(
            match &failed {
                Err(SessionError::Unreadable(unreadable)) =>
                    temporary && unreadable.agent_id == id.agent_id && unreadable.is_transient(),
                Err(SessionError::Failed(text)) => !temporary && *text == error.to_string(),
                _ => false,
            },
            "{label}, {error:?}: {failed:?}"
        );
        index
            .catch_up(&id, AgentMode::Durable, test_fingerprint(), horizon)
            .await
            .unwrap();
    }
}

#[test]
async fn a_catch_up_over_a_retained_oplog_keeps_the_original_offsets() {
    use crate::services::oplog::retention::RetentionOplogService;
    use crate::services::oplog::retention::test_oplog::store_retention_fixture;

    let kv = Arc::new(InMemoryKeyValueStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            Arc::new(InMemoryIndexedStorage::new()),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let oplog_service: Arc<dyn OplogService> =
        Arc::new(RetentionOplogService::new(primary, kv.clone()));
    let service = DefaultWorkerService::new(
        kv.clone(),
        Arc::new(ShardServiceDefault::new()),
        oplog_service.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let id = owned_agent("retained-start");
    let oplog = create_oplog(oplog_service.as_ref(), &id).await;
    let before_the_start = test_invocation_id("before-the-start".into());
    append_session(oplog.as_ref(), prepared_record(&id, &before_the_start)).await;
    let retained_start = append_memory_hint(oplog.as_ref()).await;
    let key = test_invocation_id("after-the-start".into());
    let prepared = append_session(oplog.as_ref(), prepared_record(&id, &key)).await;
    let finished = append_session(
        oplog.as_ref(),
        StreamSessionRecord::Finished(StreamSessionFinishedRecord {
            format_version: 1,
            session_key: StreamRegistrationInvocation::Local(key),
            result: Ok(()),
        }),
    )
    .await;
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    let horizon = oplog.current_oplog_index().await;
    drop(oplog);
    store_retention_fixture(
        kv.as_ref(),
        &id,
        AgentMode::Durable,
        test_fingerprint(),
        retained_start,
    )
    .await;
    // The bounded index holds another session, so the lookups read the physical index.
    let mut bounded = DurableStreamSessionIndex::default();
    bounded.insert(test_invocation_id("recent".into()), completed(1, 1));
    let status = AgentStatusRecord {
        oplog_idx: horizon,
        durable_stream_sessions: bounded,
        ..AgentStatusRecord::default()
    };

    let actual = service
        .lookup_durable_stream_session(&id, AgentMode::Durable, test_fingerprint(), &status, &key)
        .await
        .unwrap()
        .expect("the session after the start is indexed");
    assert_eq!(actual.first_prepared, Some(prepared));
    assert_eq!(actual.prepared, Some(prepared));
    assert_eq!(actual.finished, Some(finished));
    assert_eq!(
        service
            .lookup_durable_stream_session(
                &id,
                AgentMode::Durable,
                test_fingerprint(),
                &status,
                &before_the_start
            )
            .await
            .unwrap(),
        None,
        "the index covers only the retained oplog"
    );
}
