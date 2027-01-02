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

use super::*;
use crate::durable_host::durable_stream::SessionError;
use crate::services::activity::ActivityGate;
use crate::services::oplog::tests::{
    create_test_entry, default_execution_status, default_last_known_status, make_agent_metadata,
};
use crate::services::oplog::{CommitLevel, DurableStreamOplogRecord, Oplog, PrimaryOplogService};
use crate::services::worker_fork::lineage::tests::prepared;
use crate::storage::indexed::memory::InMemoryIndexedStorage;
use crate::storage::indexed::{IndexedStorage, IndexedStorageNamespace};
use crate::storage::keyvalue::KeyValueStorageError;
use crate::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;
use golem_common::base_model::durable_stream::{
    DURABLE_STREAM_FORMAT_VERSION, DurableStreamHandle, STREAM_CONSUMER_RECORD_FORMAT_VERSION,
    SessionStreamRole, StreamBindingRecord, StreamConsumerItemValueRecord,
    StreamConsumerObservation, StreamForkCutRecord, StreamId, StreamOffset,
    StreamRegistrationInvocation, StreamSessionCancelRequestedRecord, StreamSessionMappingRecord,
};
use golem_common::model::account::AccountId;
use golem_common::model::caller::Caller;
use golem_common::model::component::ComponentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::TraceId;
use golem_common::model::regions::OplogRegion;
use golem_common::model::{AgentInvocationPayload, RetryConfig};
use golem_schema::schema::SchemaFingerprintV1;
use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
use test_r::test;

struct Fixture {
    oplog_service: Arc<dyn OplogService>,
    indexed: Arc<InMemoryIndexedStorage>,
    kv: Arc<InMemoryKeyValueStorage>,
    faults: KeyValueStorageFaults,
    index: StreamSessionIndexService,
    id: OwnedAgentId,
    fingerprint: AgentFingerprint,
}

async fn fixture(name: &str) -> Fixture {
    let indexed = Arc::new(InMemoryIndexedStorage::new());
    let oplog_service: Arc<dyn OplogService> = Arc::new(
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
    let kv = Arc::new(InMemoryKeyValueStorage::new());
    let faults = KeyValueStorageFaults::default();
    let index = StreamSessionIndexService::new(
        Arc::new(FaultInjectingKeyValueStorage::new(
            kv.clone(),
            faults.clone(),
        )),
        Arc::downgrade(&oplog_service),
    );
    let id = OwnedAgentId::new(EnvironmentId::new(), &crate::test_agent_id(name));
    Fixture {
        oplog_service,
        indexed,
        kv,
        faults,
        index,
        id,
        fingerprint: AgentFingerprint(Uuid::from_u128(0x5e55_1014)),
    }
}

async fn open_oplog(fixture: &Fixture) -> Arc<dyn Oplog> {
    fixture
        .oplog_service
        .open(
            &mut fixture
                .oplog_service
                .lock_lifecycle(&fixture.id.agent_id)
                .await,
            &fixture.id,
            AgentMode::Durable,
            None,
            make_agent_metadata(
                fixture.id.agent_id,
                AccountId::new(),
                fixture.id.environment_id,
            ),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap()
}

async fn add_create_entry(fixture: &Fixture, oplog: &Arc<dyn Oplog>) {
    oplog
        .add(create_test_entry(
            fixture.id.agent_id,
            AgentMode::Durable,
            golem_common::model::component::ComponentRevision::INITIAL,
            fixture.id.environment_id,
            AccountId::new(),
            fixture.fingerprint.0,
        ))
        .await
        .unwrap();
}

fn unanswered_read(error: &SessionError, id: &OwnedAgentId) -> bool {
    matches!(error, SessionError::Unreadable(unreadable)
        if unreadable.agent_id == id.agent_id && unreadable.is_transient())
}

#[test]
#[test_r::timeout("30s")]
async fn a_manual_update_has_no_pending_stream_request() {
    let fixture = fixture("index-manual-update").await;
    let oplog = open_oplog(&fixture).await;
    add_create_entry(&fixture, &oplog).await;
    let storage_key = InvocationId::new();
    let (operation, payload) = AgentInvocationPayload::ManualUpdate {
        target_revision: ComponentRevision::new(2).unwrap(),
        requester: Caller::anonymous(),
        drain: Default::default(),
    }
    .into_stored();
    let admission = oplog
        .add(OplogEntry::pending_agent_invocation(
            None,
            storage_key,
            Box::new(operation),
            OplogPayload::Inline(Box::new(payload)),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
            Default::default(),
            false,
            None,
        ))
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    let pending = fixture
        .index
        .lookup_pending(
            &fixture.id,
            AgentMode::Durable,
            fixture.fingerprint,
            admission,
            &storage_key,
        )
        .await
        .unwrap();

    assert_eq!(pending, None);
}

#[test]
#[test_r::timeout("30s")]
async fn an_unanswered_coverage_read_is_a_temporary_read_failure_of_the_agent() {
    let fixture = fixture("index-coverage-read-fails").await;
    fixture.faults.fail(
        "read",
        1,
        KeyValueStorageError::other("index storage did not answer"),
    );

    let error = fixture
        .index
        .lookup_producer_identity(&fixture.id, AgentMode::Durable, fixture.fingerprint)
        .await
        .expect_err("the coverage read did not answer");

    assert!(unanswered_read(&error, &fixture.id), "{error:?}");
}

#[test]
#[test_r::timeout("30s")]
async fn an_unanswered_snapshot_read_is_a_temporary_read_failure_of_the_agent() {
    let fixture = fixture("index-snapshot-read-fails").await;
    fixture.faults.fail(
        "lookup",
        1,
        KeyValueStorageError::other("index storage did not answer"),
    );

    let error = fixture
        .index
        .lookup_latest(
            &fixture.id,
            AgentMode::Durable,
            fixture.fingerprint,
            &InvocationId(Uuid::from_u128(0x0016_28c5)),
        )
        .await
        .expect_err("the snapshot read did not answer");

    assert!(unanswered_read(&error, &fixture.id), "{error:?}");
}

#[test]
#[test_r::timeout("30s")]
async fn an_exact_lookup_over_corrupt_coverage_reads_its_own_horizon_below_an_unreadable_entry() {
    let fixture = fixture("index-exact-below-refold").await;
    let oplog = open_oplog(&fixture).await;
    let key = StreamSessionKey {
        callee_environment_id: fixture.id.environment_id,
        callee: fixture.id.agent_id,
        callee_fingerprint: fixture.fingerprint,
        idempotency_key: InvocationId(Uuid::from_u128(0x0016_28c4)),
    };
    add_create_entry(&fixture, &oplog).await;
    let horizon = oplog
        .add(
            DurableStreamOplogRecord::Session(
                None,
                Box::new(StreamSessionRecord::Prepared(prepared(&key))),
            )
            .into_inline_entry(),
        )
        .await
        .unwrap();
    let tail = oplog.add(OplogEntry::grow_memory(7)).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    let unreadable = tail.next();
    fixture
        .indexed
        .append(
            "test",
            "corrupt",
            "entry",
            IndexedStorageNamespace::OpLog {
                owned_agent_id: fixture.id.clone(),
                agent_mode: AgentMode::Durable,
            },
            &fixture.id.storage_key(),
            u64::from(unreadable),
            vec![0xff, 0xff, 0xff],
            None,
        )
        .await
        .unwrap();
    let namespace = StreamSessionIndexService::namespace(&fixture.id, fixture.fingerprint);
    fixture
        .kv
        .set(
            "test",
            "corrupt",
            "metadata",
            namespace.clone(),
            METADATA_FIELD,
            &[0xff, 0x13],
        )
        .await
        .unwrap();

    let status = fixture
        .index
        .lookup_persisted(
            &fixture.id,
            AgentMode::Durable,
            fixture.fingerprint,
            horizon,
            &key.idempotency_key,
        )
        .await
        .expect("the exact snapshot is readable from the oplog")
        .expect("the session is prepared at the horizon");

    assert_eq!(status.first_prepared, Some(horizon));
    assert_eq!(
        fixture
            .kv
            .get("test", "check", "metadata", namespace, METADATA_FIELD)
            .await
            .unwrap()
            .as_deref(),
        Some(&[0xff, 0x13][..]),
        "the exact lookup folds in private storage and leaves the shared coverage to other reads"
    );
}

/// The coverage probe of an exact lookup is a standalone coverage read, so it has the label and
/// entity of that read, `read / metadata`: an exact lookup over a healthy index makes the same
/// reads as a latest lookup and one more `read / metadata`.
#[test]
#[test_r::timeout("30s")]
async fn the_coverage_probe_of_an_exact_lookup_is_a_coverage_read() {
    let fixture = fixture("index-exact-probe-label").await;
    let oplog = open_oplog(&fixture).await;
    add_create_entry(&fixture, &oplog).await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let horizon = oplog.current_oplog_index().await;
    let key = InvocationId(Uuid::from_u128(0x0016_28f6));
    fixture
        .index
        .lookup_latest(&fixture.id, AgentMode::Durable, fixture.fingerprint, &key)
        .await
        .unwrap();
    let counts = || {
        (
            fixture.faults.attempts(),
            fixture.faults.entity_calls("read", "metadata"),
        )
    };

    let before = counts();
    fixture
        .index
        .lookup_latest(&fixture.id, AgentMode::Durable, fixture.fingerprint, &key)
        .await
        .unwrap();
    let after = counts();
    let latest = (after.0 - before.0, after.1 - before.1);
    fixture
        .index
        .lookup_persisted(
            &fixture.id,
            AgentMode::Durable,
            fixture.fingerprint,
            horizon,
            &key,
        )
        .await
        .unwrap();
    let exact = (counts().0 - after.0, counts().1 - after.1);

    assert_eq!(exact, (latest.0 + 1, latest.1 + 1));
}

async fn prepare_horizon(
    fixture: &Fixture,
    oplog: &Arc<dyn Oplog>,
    key: &StreamSessionKey,
) -> OplogIndex {
    add_create_entry(fixture, oplog).await;
    let horizon = oplog
        .add(
            DurableStreamOplogRecord::Session(
                None,
                Box::new(StreamSessionRecord::Prepared(prepared(key))),
            )
            .into_inline_entry(),
        )
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    horizon
}

fn session_key(fixture: &Fixture, key: u128) -> StreamSessionKey {
    StreamSessionKey {
        callee_environment_id: fixture.id.environment_id,
        callee: fixture.id.agent_id,
        callee_fingerprint: fixture.fingerprint,
        idempotency_key: InvocationId(Uuid::from_u128(key)),
    }
}

#[test]
#[test_r::timeout("30s")]
async fn a_failed_discard_preserves_the_private_read_error() {
    let fixture = fixture("index-failed-read-and-discard").await;
    let oplog = open_oplog(&fixture).await;
    let key = session_key(&fixture, 1);
    let horizon = prepare_horizon(&fixture, &oplog, &key).await;
    fixture
        .faults
        .fail("lookup", 1, KeyValueStorageError::other("read failed"));
    fixture.faults.fail(
        "refold_discard",
        1,
        KeyValueStorageError::other("discard failed"),
    );

    let error = fixture
        .index
        .scratch_lookup(
            &fixture.id,
            AgentMode::Durable,
            fixture.fingerprint,
            &key.idempotency_key,
            SessionLookup::Exact(horizon),
        )
        .await
        .unwrap_err();

    assert!(unanswered_read(&error, &fixture.id), "{error:?}");
    assert_eq!(fixture.faults.calls("refold_discard"), 1);
}

#[test]
#[test_r::timeout("30s")]
async fn a_failed_discard_preserves_the_private_snapshot() {
    let fixture = fixture("index-failed-discard").await;
    let oplog = open_oplog(&fixture).await;
    let key = session_key(&fixture, 1);
    let horizon = prepare_horizon(&fixture, &oplog, &key).await;
    fixture.faults.fail(
        "refold_discard",
        1,
        KeyValueStorageError::other("discard failed"),
    );

    let status = fixture
        .index
        .scratch_lookup(
            &fixture.id,
            AgentMode::Durable,
            fixture.fingerprint,
            &key.idempotency_key,
            SessionLookup::Exact(horizon),
        )
        .await
        .unwrap()
        .unwrap();

    assert_eq!(status.first_prepared, Some(horizon));
    assert_eq!(fixture.faults.calls("refold_discard"), 1);
}

#[test]
#[test_r::timeout("30s")]
async fn cancelling_a_private_fold_discards_the_staged_rows() {
    let fixture = fixture("index-cancel-private-fold").await;
    let oplog = open_oplog(&fixture).await;
    let key = session_key(&fixture, 1);
    let horizon = prepare_horizon(&fixture, &oplog, &key).await;
    let activity = ActivityGate::new();
    let read = fixture.faults.pause_next("lookup");

    activity
        .try_enter()
        .unwrap()
        .scope(async {
            let lookup = fixture.index.scratch_lookup(
                &fixture.id,
                AgentMode::Durable,
                fixture.fingerprint,
                &key.idempotency_key,
                SessionLookup::Exact(horizon),
            );
            tokio::pin!(lookup);
            tokio::select! {
                _ = read.entered() => assert!(!fixture.kv.kvs().is_empty()),
                result = &mut lookup => panic!("private read finished before the gate: {result:?}"),
            }
        })
        .await;
    activity.wait_drained().await;

    assert_eq!(fixture.faults.calls("refold_discard"), 1);
    assert!(fixture.kv.kvs().is_empty());
}

#[test]
#[test_r::timeout("2 minutes")]
async fn paired_revert_above_64_mib_has_the_same_consumer_positions_warm_and_cold() {
    const PACKED_BYTES: usize = 52 * 1024;
    const RETAINED: usize = 1261;
    const REMOVED: usize = 3;
    const { assert!(RETAINED * PACKED_BYTES > 64 * 1024 * 1024) };
    let fixture = fixture("index-large-revert").await;
    let oplog = open_oplog(&fixture).await;
    add_create_entry(&fixture, &oplog).await;
    let key = session_key(&fixture, 1);
    let mut input = session_key(&fixture, 2);
    input.callee = crate::test_agent_id("foreign-producer");
    let handle = DurableStreamHandle {
        format_version: DURABLE_STREAM_FORMAT_VERSION,
        stream_id: StreamId(Uuid::from_u128(3)),
        producer_environment_id: input.callee_environment_id,
        producer: input.callee,
        expected_producer_fingerprint: input.callee_fingerprint,
        producer_generation: OplogIndex::NONE,
        source_invocation: input,
        component_revision: ComponentRevision::INITIAL,
        element_schema_fingerprint: SchemaFingerprintV1([0; 32]),
    };
    let mut request = prepared(&key);
    request
        .attempt
        .invocation
        .stream_handles
        .push(handle.clone());
    request
        .stream_mappings
        .push(StreamBindingRecord::foreign(&StreamSessionMappingRecord {
            transport_stream_id: 0,
            handle,
            role: SessionStreamRole::Input,
        }));
    let prepared_index = oplog
        .add(
            DurableStreamOplogRecord::Session(
                None,
                Box::new(StreamSessionRecord::Prepared(request)),
            )
            .into_inline_entry(),
        )
        .await
        .unwrap();
    let reader = LocalStreamReaderId {
        introducing_oplog_index: prepared_index,
        binding_slot: 0,
    };
    let mut positions = Vec::new();
    let mut ordinal = 0;
    for batch in 0..RETAINED + REMOVED {
        let item = StreamConsumerItemValueRecord {
            format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
            observation: StreamConsumerObservation::Host,
            reobserves: None,
            session_key: StreamRegistrationInvocation::Local(key.idempotency_key),
            reader_id: reader,
            source_offset: StreamOffset::new(OplogIndex::from_u64(batch as u64 + 1), 0),
            consumer_read_ordinal: ordinal,
            value: vec![batch as u8; PACKED_BYTES],
            packed_u8: true,
            recursive_mappings: Vec::new(),
        };
        ordinal += item.logical_item_count() as u64;
        let record = StreamSessionRecord::ConsumerItemValue(item);
        positions.push(
            oplog
                .add(DurableStreamOplogRecord::Session(None, Box::new(record)).into_inline_entry())
                .await
                .unwrap(),
        );
    }
    oplog.commit(CommitLevel::Always).await.unwrap();
    let id = &fixture.id;
    let fingerprint = fixture.fingerprint;
    let mode = AgentMode::Durable;
    let region = OplogRegion {
        start: positions[RETAINED],
        end: *positions.last().unwrap(),
    };
    fixture
        .index
        .catch_up(id, mode, fingerprint, region.end)
        .await
        .unwrap();
    let page_size = CONSUMER_JOURNAL_INDEX_PAGE_SIZE as usize;
    let last_page = RETAINED / page_size;
    assert_eq!(
        fixture
            .index
            .read_consumer_page(id, mode, fingerprint, &key, reader, last_page as u64)
            .await
            .unwrap(),
        positions[last_page * page_size..]
    );

    let cut = StreamSessionRecord::ForkCut(StreamForkCutRecord {
        format_version: DURABLE_STREAM_FORMAT_VERSION,
        request_hash: vec![2; 32],
        creation_fingerprint: fingerprint,
        export: None,
        cut_index: positions[RETAINED - 1],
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
                Box::new(Caller::anonymous()),
            ),
            Box::new(move |_| marker),
        )
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    let cold = StreamSessionIndexService::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        Arc::downgrade(&fixture.oplog_service),
    );
    let horizon = oplog.current_oplog_index().await;
    for index in [&fixture.index, &cold] {
        index
            .catch_up(id, mode, fingerprint, horizon)
            .await
            .unwrap();
        let control = index
            .lookup_control_metadata(id, mode, fingerprint, &key)
            .await
            .unwrap();
        assert_eq!(control.consumer_record_count(reader), RETAINED as u64);
        for (page, expected) in positions[..RETAINED].chunks(page_size).enumerate() {
            let actual = index
                .read_consumer_page(id, mode, fingerprint, &key, reader, page as u64)
                .await
                .unwrap();
            assert_eq!(actual, expected);
        }
    }
}

/// Runs an exact lookup at `horizon` and runs `interleave` after its coverage probe answered and
/// before its catch-up reads the coverage.
async fn exact_lookup_with_change_after_probe(
    fixture: &Fixture,
    horizon: OplogIndex,
    key: &InvocationId,
    interleave: impl AsyncFnOnce(),
) -> Result<Option<DurableStreamSessionStatus>, SessionError> {
    let probe = fixture.faults.pause_next("read");
    let lookup = fixture.index.lookup_persisted(
        &fixture.id,
        AgentMode::Durable,
        fixture.fingerprint,
        horizon,
        key,
    );
    let drive = async {
        probe.entered().await;
        let catch_up = fixture.faults.pause_next("read");
        probe.release();
        catch_up.entered().await;
        interleave().await;
        catch_up.release();
    };
    let (result, ()) = tokio::join!(lookup, drive);
    result
}

/// Another writer can publish coverage above the horizon of an exact lookup after its probe saw
/// no coverage. The lookup still answers at its horizon.
#[test]
#[test_r::timeout("30s")]
async fn an_exact_lookup_answers_its_horizon_when_another_writer_advances_absent_coverage() {
    let fixture = fixture("index-exact-absent-advanced").await;
    let oplog = open_oplog(&fixture).await;
    let key = session_key(&fixture, 0x0016_28a1);
    let horizon = prepare_horizon(&fixture, &oplog, &key).await;
    // A record above the horizon that changes the session, so the state at the horizon differs
    // from the newer state that the other writer publishes.
    oplog
        .add(
            DurableStreamOplogRecord::Session(
                None,
                Box::new(StreamSessionRecord::CancelRequested(
                    StreamSessionCancelRequestedRecord {
                        format_version: DURABLE_STREAM_FORMAT_VERSION,
                        session_key: StreamRegistrationInvocation::Local(key.idempotency_key),
                    },
                )),
            )
            .into_inline_entry(),
        )
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    let writer =
        StreamSessionIndexService::new(fixture.kv.clone(), Arc::downgrade(&fixture.oplog_service));

    let status =
        exact_lookup_with_change_after_probe(&fixture, horizon, &key.idempotency_key, async || {
            writer
                .lookup_latest(
                    &fixture.id,
                    AgentMode::Durable,
                    fixture.fingerprint,
                    &key.idempotency_key,
                )
                .await
                .unwrap();
        })
        .await
        .expect("the exact lookup answers at its horizon")
        .expect("the session is prepared at the horizon");

    assert_eq!(status.first_prepared, Some(horizon));
    assert!(
        !status.cancellation_requested,
        "the lookup answers with the session at its horizon, not with the newer session"
    );
}

/// The coverage can become unreadable after the probe of an exact lookup read it within the
/// horizon. The repair of the shared index then reads an unreadable entry above the horizon, and
/// the lookup still answers at its horizon.
#[test]
#[test_r::timeout("30s")]
async fn an_exact_lookup_answers_its_horizon_when_coverage_becomes_corrupt_after_the_probe() {
    let fixture = fixture("index-exact-corrupt-after-probe").await;
    let oplog = open_oplog(&fixture).await;
    let key = session_key(&fixture, 0x0016_28a2);
    let horizon = prepare_horizon(&fixture, &oplog, &key).await;
    fixture
        .index
        .lookup_latest(
            &fixture.id,
            AgentMode::Durable,
            fixture.fingerprint,
            &key.idempotency_key,
        )
        .await
        .unwrap();
    let tail = oplog.add(OplogEntry::grow_memory(7)).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    fixture
        .indexed
        .append(
            "test",
            "corrupt",
            "entry",
            IndexedStorageNamespace::OpLog {
                owned_agent_id: fixture.id.clone(),
                agent_mode: AgentMode::Durable,
            },
            &fixture.id.storage_key(),
            u64::from(tail.next()),
            vec![0xff, 0xff, 0xff],
            None,
        )
        .await
        .unwrap();
    let namespace = StreamSessionIndexService::namespace(&fixture.id, fixture.fingerprint);

    let status =
        exact_lookup_with_change_after_probe(&fixture, horizon, &key.idempotency_key, async || {
            fixture
                .kv
                .set(
                    "test",
                    "corrupt",
                    "metadata",
                    namespace.clone(),
                    METADATA_FIELD,
                    &[0xff, 0x13],
                )
                .await
                .unwrap();
        })
        .await
        .expect("the exact lookup answers at its horizon")
        .expect("the session is prepared at the horizon");

    assert_eq!(status.first_prepared, Some(horizon));
}
