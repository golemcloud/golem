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
use crate::services::oplog::tests::{
    ReadCountingIndexedStorage, create_test_entry, default_execution_status,
    default_last_known_status, make_agent_metadata,
};
use crate::services::oplog::{OplogError, PrimaryOplogService};
use crate::storage::indexed::IndexedStorageError;
use crate::worker::tasks::{RuntimeAppendTasks, WorkerTasks};
use golem_common::model::ShardEpoch;
use golem_common::model::account::AccountId;
use golem_common::model::component::ComponentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::{
    HostRequestNoInput, HostResponseMonotonicClockTimestamp, host_functions::MonotonicClockNow,
};
use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
use test_r::test;
use tokio::sync::oneshot;

struct Call {
    storage: Arc<ReadCountingIndexedStorage>,
    oplog: Arc<dyn Oplog>,
    start: RecordedRequest,
    recovery: EffectPersistenceRecovery,
}

async fn recorded_call(max_payload_size: usize) -> Call {
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let retry = RetryConfig {
        max_attempts: 1,
        ..RetryConfig::default()
    };
    let service = Arc::new(
        PrimaryOplogService::new(
            storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            100,
            100,
            max_payload_size,
            32,
            retry.clone(),
        )
        .await,
    );
    let mode = AgentMode::Durable;
    let agent = OwnedAgentId::new(EnvironmentId::new(), &crate::test_agent_id("local-effect"));
    let metadata = make_agent_metadata(agent.agent_id, AccountId::new(), agent.environment_id());
    let fingerprint = metadata.fingerprint;
    let create = create_test_entry(
        agent.agent_id,
        mode,
        ComponentRevision::new(1).unwrap(),
        agent.environment_id(),
        metadata.created_by,
        fingerprint.0,
    );
    let oplog = service
        .create_fresh(
            &mut service.lock_lifecycle(&agent.agent_id).await,
            &agent,
            mode,
            create,
            metadata,
            default_last_known_status(),
            default_execution_status(mode),
            Some(ShardEpoch(5)),
        )
        .await
        .unwrap();
    let (start, upload) = start::append_start(
        &oplog,
        start::StartHeader {
            parent_start_index: None,
            function_name: MonotonicClockNow::HOST_FUNCTION_NAME,
            invocation_id: None,
            observational_owner: None,
            durable_function_type: DurableFunctionType::ReadLocal,
            denial: None,
            creation_record: None,
            tool_contract: None,
        },
        |_| Ok((HostRequest::NoInput(HostRequestNoInput {}), None)),
        |_, _| {},
    )
    .await
    .unwrap();
    upload.wait().await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    let recovery = EffectPersistenceRecovery {
        service,
        agent,
        mode,
        fingerprint,
        retry,
        start: start.index,
        expected_start: serialize(&*start.entry).unwrap(),
    };
    Call {
        storage,
        oplog,
        start,
        recovery,
    }
}

#[test]
async fn retained_starts_release_decoded_requests_and_reload_the_payload() {
    for limit in [0, 1024] {
        let Call { oplog, start, .. } = recorded_call(limit).await;
        let expected = HostRequest::NoInput(HostRequestNoInput {});
        match start.payload().unwrap() {
            OplogPayload::External { cached: None, .. } if limit == 0 => {}
            OplogPayload::SerializedInline { cached: None, .. } if limit != 0 => {}
            _ => panic!("the live Start must keep only its encoded request or reference"),
        }
        let mut entry = (*start.entry).clone();
        let OplogEntry::Start {
            request:
                Some(
                    OplogPayload::External { cached, .. }
                    | OplogPayload::SerializedInline { cached, .. },
                ),
            ..
        } = &mut entry
        else {
            unreachable!()
        };
        let decoded = Arc::new(expected.clone());
        let weak = Arc::downgrade(&decoded);
        *cached = Some(decoded);
        let claimed = RecordedRequest::new(start.index, entry);
        assert!(weak.upgrade().is_none());
        for evidence in [start, claimed] {
            assert_eq!(
                oplog
                    .download_payload(evidence.payload().unwrap())
                    .await
                    .unwrap(),
                expected
            );
        }
    }
}

#[test]
#[test_r::timeout("10s")]
async fn failed_effect_receipt_checks_only_the_assigned_slot_in_the_original_incarnation() {
    #[derive(Clone, Copy, Debug)]
    enum Case {
        LostAck,
        Repaired,
        Refused,
        Unreadable,
        Replaced,
    }
    use Case::*;
    for case in [LostAck, Repaired, Refused, Unreadable, Replaced] {
        let Call {
            storage,
            oplog,
            start,
            mut recovery,
        } = recorded_call(0).await;
        let end = OplogEntry::End {
            timestamp: Timestamp::now_utc(),
            start_index: start.index,
            response: Some(OplogPayload::Inline(Box::new(
                HostResponse::MonotonicClockTimestamp(HostResponseMonotonicClockTimestamp {
                    nanos: 71,
                }),
            ))),
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
            tool_contract: None,
        };
        // Leave a sibling ahead of the terminal in the writer queue without polling its receipt.
        let sibling = oplog.enqueue_add(OplogEntry::grow_memory(13));
        if matches!(case, Refused) {
            storage.fence_next_append_many();
            assert!(matches!(
                oplog.commit(CommitLevel::Always).await,
                Err(OplogError::Fenced(_))
            ));
        }
        let (assigned, index) = oneshot::channel();
        let stored = if matches!(case, Repaired) {
            OplogEntry::grow_memory(29)
        } else {
            end.clone()
        };
        let (effect, outcome) = oneshot::channel::<Result<OplogIndex, ()>>();
        let accepted =
            accept_access_terminal_effect(&(), &oplog, Some(assigned), stored, |_, accept| {
                accept(effect)
            })
            .unwrap();
        assert_eq!(sibling.await.unwrap(), OplogIndex::from_u64(3));
        if matches!(case, Repaired) {
            // A byte-identical later repair cannot prove that the original slot persisted.
            assert_eq!(
                oplog.add(end.clone()).await.unwrap(),
                OplogIndex::from_u64(5)
            );
        }
        if matches!(case, Unreadable) {
            storage.set_read_error(Some(IndexedStorageError::Other("unreadable".into())));
        }
        if matches!(case, Replaced) {
            recovery.fingerprint = AgentFingerprint(uuid::Uuid::new_v4());
        }
        storage.take_read_ranges();
        let worker = Arc::new(());
        let tasks = WorkerTasks::default().for_worker(worker.clone());
        let recordings = RuntimeAppendTasks::default();
        let (handoff, terminal) = prepare_access_terminal_effect_with_recovery(
            &tasks,
            recordings.register().unwrap(),
            async { Ok(()) },
            |effect: oneshot::Sender<Result<OplogIndex, ()>>, idx| effect.send(Ok(idx)).unwrap(),
            |_| async {},
            Some(TerminalEffectRecovery {
                resolve: Box::pin(recovery.resolve(oplog, index, end)),
                forfeit: Box::new(|effect: oneshot::Sender<Result<OplogIndex, ()>>| {
                    effect.send(Err(())).unwrap()
                }),
            }),
        )
        .unwrap();
        let (effect, receipt) = accepted;
        assert!(
            handoff
                .send((
                    effect,
                    Box::pin(async move {
                        receipt.await?;
                        Err(OplogError::Payload("lost acknowledgement".into()))
                    })
                ))
                .is_ok()
        );
        let OrderedAppend::Receipt(completed) = terminal else {
            unreachable!()
        };
        assert!(completed.await.unwrap().is_err());
        recordings.seal_and_wait().await;
        let ranges = storage.take_read_ranges();
        let expected = match case {
            LostAck | Repaired => vec![(1, 1), (2, 2), (4, 4), (1, 1)],
            Refused => vec![(1, 1), (2, 2), (1, 1)],
            Unreadable | Replaced => vec![(1, 1)],
        };
        assert_eq!(ranges, expected, "{case:?}");
        match case {
            LostAck => assert_eq!(outcome.await.unwrap(), Ok(OplogIndex::from_u64(4))),
            Repaired | Refused => assert!(outcome.await.is_err(), "{case:?} must refund"),
            Unreadable | Replaced => assert_eq!(outcome.await.unwrap(), Err(())),
        }
    }
}
