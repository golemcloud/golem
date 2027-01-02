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
use golem_common::base_model::durable_stream::StreamConsumerObservation;
use golem_common::base_model::oplog::attachment::{
    AcceptedAttachmentWriteEnd, ToolAttachmentId, ToolAttachmentReadObservation,
    ToolAttachmentReadOutcome, ToolAttachmentSlot,
};
use golem_common::model::OplogIndex;
use std::sync::Arc;
use test_r::test;

struct Reader(Option<OplogEntry>);

#[test]
async fn only_sanitized_awaited_rpc_facts_can_be_copied() {
    let id = test_invocation_id("fork-protocol".into());
    for record in [
        AwaitedRpcRecord::Forked { invocation_id: id },
        AwaitedRpcRecord::Disposition {
            invocation_id: id,
            reservation_index: OplogIndex::INITIAL,
            disposition: golem_common::model::oplog::DroppedRpcCancelDisposition::Fenced,
        },
    ] {
        let sanitized = matches!(record, AwaitedRpcRecord::Forked { .. });
        let mut entry = OplogEntry::awaited_rpc(OplogPayload::Inline(Box::new(record)));
        let result = copy_entry_payloads(
            &mut entry,
            OplogIndex::INITIAL,
            &Reader(None),
            |_, _| -> std::future::Ready<Result<RawOplogPayload, String>> {
                panic!("protocol authority must never be copied")
            },
        )
        .await;
        assert_eq!(result.is_ok(), sanitized);
    }
}

#[async_trait::async_trait]
impl InvocationResultReader for Reader {
    async fn read(
        &self,
        _permit: &crate::services::oplog::ReadPermit,
        _: OplogIndex,
    ) -> anyhow::Result<OplogEntry> {
        Ok(self
            .0
            .clone()
            .expect("only a returned reference reads history"))
    }

    async fn download<T: BinaryCodec + Debug + Clone + PartialEq + Send + Sync + 'static>(
        &self,
        _: OplogPayload<T>,
    ) -> anyhow::Result<T> {
        panic!("fork validation must not download a value; copying owns the only download")
    }

    async fn download_bytes(
        &self,
        _: golem_common::model::oplog::PayloadId,
        _: Vec<u8>,
    ) -> Result<Vec<u8>, crate::services::oplog::RawOplogPayloadDownloadError> {
        panic!("no test payload is external")
    }
}

#[test]
async fn shared_pending_and_started_payloads_rehome_independently() {
    use golem_common::model::card::{InvocationWalletPin, WalletVersionToken};
    use golem_common::model::invocation_context::InvocationContextStack;
    use golem_common::model::{
        InvocationRequestOperation, StoredAgentInvocationPayload, Timestamp,
    };

    let source_id = PayloadId::new();
    let source_hash = vec![7; 16];
    let operation = InvocationRequestOperation::SaveSnapshot;
    let payload: OplogPayload<StoredAgentInvocationPayload> = OplogPayload::External {
        payload_id: source_id.clone(),
        md5_hash: source_hash.clone(),
        cached: None,
    };
    let context = InvocationContextStack::fresh_rounded();
    let mut entries = [
        OplogEntry::pending_agent_invocation(
            None,
            test_invocation_id("shared".to_string()),
            Box::new(operation.clone()),
            payload.clone(),
            context.trace_id.clone(),
            context.trace_states.clone(),
            context.to_oplog_data(),
            Default::default(),
            true,
            None,
        ),
        OplogEntry::AgentInvocationStarted {
            ancestors: Default::default(),
            timestamp: Timestamp::now_utc(),
            invocation_id: test_invocation_id("shared".to_string()),
            operation: Box::new(operation),
            payload,
            trace_id: context.trace_id,
            trace_states: context.trace_states,
            invocation_context: Vec::new(),
            wallet_pin: Box::new(InvocationWalletPin {
                wallet_token: WalletVersionToken {
                    wallet_id_hash: [0; 32],
                    generation: 9,
                },
                pinned_card_ids: Vec::new(),
                scope_card_id: None,
            }),
        },
    ];
    let mut targets = Vec::new();
    for entry in &mut entries {
        let target_id = PayloadId::new();
        copy_entry_payloads(entry, OplogIndex::INITIAL, &Reader(None), |id, hash| {
            assert_eq!(id, source_id);
            assert_eq!(hash, source_hash);
            std::future::ready(Ok(RawOplogPayload::External {
                payload_id: target_id.clone(),
                md5_hash: source_hash.clone(),
            }))
        })
        .await
        .unwrap();
        let payload = match entry {
            OplogEntry::PendingAgentInvocation { payload, .. }
            | OplogEntry::AgentInvocationStarted { payload, .. } => payload,
            _ => unreachable!(),
        };
        assert!(
            matches!(payload, OplogPayload::External { payload_id, cached: None, .. }
                if *payload_id == target_id && *payload_id != source_id)
        );
        targets.push(target_id);
    }
    assert_ne!(targets[0], targets[1]);
}

#[test]
async fn copies_external_payload_even_when_cached_and_preserves_bytes() {
    let source_id = PayloadId::new();
    let source_hash = vec![3; 16];
    let source_bytes = vec![3, 19, 41, 97];
    let mut payload = OplogPayload::External {
        payload_id: source_id.clone(),
        md5_hash: source_hash.clone(),
        cached: Some(Arc::new(vec![99u8])),
    };
    let mut copies = 0;
    copy_payload(&mut payload, &mut |id, hash| {
        copies += 1;
        assert_eq!(id, source_id);
        assert_eq!(hash, source_hash);
        std::future::ready(Ok(RawOplogPayload::SerializedInline(source_bytes.clone())))
    })
    .await
    .unwrap();
    assert_eq!(copies, 1);
    assert!(
        matches!(payload, OplogPayload::SerializedInline { bytes, cached: None } if bytes == source_bytes)
    );
}

#[test]
async fn inline_and_absent_payloads_do_not_touch_blob_storage() {
    let mut payload = OplogPayload::Inline(Box::new(vec![1u8, 9]));
    copy_payload(&mut payload, &mut |_,
                                     _|
     -> std::future::Ready<
        Result<RawOplogPayload, String>,
    > {
        panic!("inline payload must not be copied")
    })
    .await
    .unwrap();
    assert_eq!(payload, OplogPayload::Inline(Box::new(vec![1u8, 9])));
    let mut entry = OplogEntry::end(OplogIndex::INITIAL, None, false, None, None, None);
    copy_entry_payloads(
        &mut entry,
        OplogIndex::INITIAL,
        &Reader(None),
        |_, _| -> std::future::Ready<Result<RawOplogPayload, String>> {
            panic!("absent payload must not be copied")
        },
    )
    .await
    .unwrap();
}

#[test]
async fn a_fork_keeps_the_cancelled_terminal_without_outbound_authority() {
    let mut entry = OplogEntry::Cancelled {
        timestamp: golem_common::model::Timestamp::now_utc(),
        start_index: OplogIndex::from_u64(7),
        partial: None,
        span_finished: None,
        awaited_rpc_binding: Some(OplogIndex::from_u64(8)),
    };
    copy_entry_payloads(
        &mut entry,
        OplogIndex::from_u64(9),
        &Reader(None),
        |_, _| -> std::future::Ready<Result<RawOplogPayload, String>> {
            panic!("absent partial payload must not be copied")
        },
    )
    .await
    .unwrap();
    assert!(matches!(entry, OplogEntry::Cancelled {
        start_index,
        awaited_rpc_binding: None,
        partial: None,
        ..
    } if start_index == OplogIndex::from_u64(7)));
}

#[test]
async fn a_fork_downloads_an_external_finished_payload_only_to_copy_it() {
    let source_id = PayloadId::new();
    let source_hash = vec![3; 16];
    let mut terminal = OplogEntry::agent_invocation_finished(
        test_invocation_id("scalar".into()),
        FinishedResult::Payload(OplogPayload::External {
            payload_id: source_id.clone(),
            md5_hash: source_hash.clone(),
            cached: None,
        }),
        Some("scalar".into()),
        29,
        golem_common::model::component::ComponentRevision::INITIAL,
        false,
        None,
    );
    let mut downloads = 0;
    copy_entry_payloads(
        &mut terminal,
        OplogIndex::from_u64(18),
        &Reader(None),
        |id, hash| {
            assert_eq!(id, source_id);
            assert_eq!(hash, source_hash);
            downloads += 1;
            std::future::ready(Ok(RawOplogPayload::SerializedInline(vec![3, 19, 41])))
        },
    )
    .await
    .unwrap();
    assert_eq!(downloads, 1);
    assert!(matches!(terminal, OplogEntry::AgentInvocationFinished {
        result: FinishedResult::Payload(OplogPayload::SerializedInline { bytes, .. }), ..
    } if bytes == vec![3, 19, 41]));
}

#[test]
async fn a_fork_copies_an_external_tool_result_contract() {
    let source_id = PayloadId::new();
    let digest = [5; 32];
    let mut entry = OplogEntry::tool_result_contract(
        digest,
        OplogPayload::External {
            payload_id: source_id.clone(),
            md5_hash: vec![3; 16],
            cached: None,
        },
    );
    copy_entry_payloads(
        &mut entry,
        OplogIndex::from_u64(18),
        &Reader(None),
        |id, _| {
            assert_eq!(id, source_id);
            std::future::ready(Ok(RawOplogPayload::SerializedInline(vec![3, 19, 41])))
        },
    )
    .await
    .unwrap();
    assert!(matches!(entry, OplogEntry::ToolResultContract {
        digest: copied, contract: OplogPayload::SerializedInline { bytes, .. }, ..
    } if copied == digest && bytes == vec![3, 19, 41]));
}

#[test]
async fn a_fork_preserves_a_finished_return_reference_without_copying_another_payload() {
    let reference = OplogIndex::from_u64(17);
    let returned = OplogEntry::agent_invocation_returned(
        test_invocation_id("stream".into()),
        OplogPayload::External {
            payload_id: PayloadId::new(),
            md5_hash: vec![7; 16],
            cached: None,
        },
        Some("stream".into()),
        golem_common::model::component::ComponentRevision::INITIAL,
    );
    let mut terminal = OplogEntry::agent_invocation_finished(
        test_invocation_id("stream".into()),
        golem_common::model::oplog::FinishedResult::Returned(reference),
        Some("stream".into()),
        29,
        golem_common::model::component::ComponentRevision::INITIAL,
        false,
        None,
    );
    let expected = terminal.clone();
    copy_entry_payloads(
        &mut terminal,
        reference.next(),
        &Reader(Some(returned)),
        |_, _| -> std::future::Ready<Result<RawOplogPayload, String>> {
            panic!("the early return is the only payload a fork must copy")
        },
    )
    .await
    .unwrap();
    assert_eq!(terminal, expected);
}

#[test]
async fn visits_every_stream_payload_and_snapshot_update() {
    fn external<T: BinaryCodec + Debug + Clone + PartialEq>() -> OplogPayload<T> {
        OplogPayload::External {
            payload_id: PayloadId::new(),
            md5_hash: vec![11; 16],
            cached: None,
        }
    }
    let mut entries = vec![
        OplogEntry::ToolAttachmentRead {
            timestamp: golem_common::model::Timestamp::now_utc(),
            entity_parent_start_index: Some(OplogIndex::INITIAL),
            observation: Box::new(ToolAttachmentReadObservation {
                attachment: ToolAttachmentId {
                    creation_start: OplogIndex::INITIAL,
                    slot: ToolAttachmentSlot::Stdout,
                },
                logical_invocation: test_invocation_id("attachment".into()),
                observation: StreamConsumerObservation::Guest {
                    parent_start_index: None,
                    invocation: None,
                },
                ordinal: 0,
                read_attempt_ordinal: 3,
                outcome: ToolAttachmentReadOutcome::TypedChunk(AcceptedAttachmentWriteEnd(
                    OplogIndex::from_u64(3),
                )),
                reobserves: None,
            }),
            payload: Some(OplogPayload::External {
                payload_id: PayloadId::new(),
                md5_hash: vec![11; 16],
                cached: Some(Arc::new(vec![99u8])),
            }),
        },
        OplogEntry::Snapshot {
            timestamp: golem_common::model::Timestamp::now_utc(),
            data: external(),
            mime_type: "application/octet-stream".to_string(),
            active_cards: Vec::new(),
            wallet_generation: 0,
            filesystem_snapshot: None,
            bootstrap: None,
            parked_invocations: 0,
        },
        OplogEntry::stream_registered(None, external(), None),
        OplogEntry::stream_items(None, external(), None),
        OplogEntry::stream_terminal(None, external(), None),
        OplogEntry::stream_session(None, external(), None, None),
        OplogEntry::agent_invocation_returned(
            test_invocation_id("returned".into()),
            external(),
            Some("stream".into()),
            golem_common::model::component::ComponentRevision::INITIAL,
        ),
        OplogEntry::agent_invocation_finished(
            test_invocation_id("scalar".into()),
            golem_common::model::oplog::FinishedResult::Payload(external()),
            Some("scalar".into()),
            0,
            golem_common::model::component::ComponentRevision::INITIAL,
            true,
            None,
        ),
        OplogEntry::pending_update(
            UpdateDescription::SnapshotBased {
                target_revision: golem_common::model::component::ComponentRevision::INITIAL,
                payload: external(),
                mime_type: "application/octet-stream".to_string(),
                filesystem_snapshot: None,
            },
            None,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ),
    ];
    for entry in &mut entries {
        let mut copies = 0;
        copy_entry_payloads(entry, OplogIndex::INITIAL, &Reader(None), |_, _| {
            copies += 1;
            std::future::ready(Ok(RawOplogPayload::SerializedInline(vec![3, 19, 41])))
        })
        .await
        .unwrap();
        assert_eq!(copies, 1);
        copy_entry_payloads(
            entry,
            OplogIndex::INITIAL,
            &Reader(None),
            |_, _| -> std::future::Ready<Result<RawOplogPayload, String>> {
                panic!("copied inline payload must not retain a source reference")
            },
        )
        .await
        .unwrap();
    }
    if let OplogEntry::ToolAttachmentRead {
        observation,
        payload,
        ..
    } = &mut entries[0]
    {
        observation.reobserves = Some(OplogIndex::from_u64(5));
        *payload = None;
    }
    copy_entry_payloads(
        &mut entries[0],
        OplogIndex::INITIAL,
        &Reader(None),
        |_, _| -> std::future::Ready<Result<RawOplogPayload, String>> {
            panic!("reobservation must not own another body")
        },
    )
    .await
    .unwrap();
}

#[test]
async fn failed_copy_leaves_source_reference_intact() {
    let mut payload: OplogPayload<Vec<u8>> = OplogPayload::External {
        payload_id: PayloadId::new(),
        md5_hash: vec![5; 16],
        cached: None,
    };
    let original = payload.clone();
    let result = copy_payload(&mut payload, &mut |_, _| {
        std::future::ready(Err("upload failed".to_string()))
    })
    .await;
    assert_eq!(result, Err("upload failed".to_string()));
    assert_eq!(payload, original);
}

fn test_invocation_id(value: String) -> InvocationId {
    InvocationId(Uuid::new_v5(&Uuid::NAMESPACE_OID, value.as_bytes()))
}
