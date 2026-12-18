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

use super::reading::{GuestSearchBatch, guest_search_batch, search_public_oplog};
use super::*;
use crate::services::golem_config::ScanBudget;
use crate::services::oplog::TEST_READ;
use crate::services::oplog::retention::OplogRetention;
use crate::services::oplog::{CommitLevel, Oplog, OplogOps, PrimaryOplogService};
use crate::storage::indexed::memory::InMemoryIndexedStorage;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::AgentTypeName;

use crate::read_only_lock;
use golem_common::model::component::ComponentName;
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::entity::{
    EntityActivation, EntityActivationPolicy, EntityInvocationPlan, EntityInvocationPlanLayer,
    EntityInvocationPlanReference, ExecutableTarget, FilesystemCapability,
    ToolInvocationDescriptor, ToolMiddlewareName,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::SpanId;
use golem_common::model::json::NormalizedJsonValue;
use golem_common::model::oplog::payload::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::types::{
    RecordedToolResult, SecretRevealAudit, SerializableDateTime, SerializableEntityBodyExecution,
    SerializableHttpErrorCode, SerializableHttpMethod, SerializableIpAddress,
    SerializableP3HttpBodyChunk, SerializableP3HttpClientSend, SerializableP3HttpClientSendResult,
    SerializableP3HttpConsumeBodyResult, SerializableP3HttpRequestOptions,
    SerializableP3HttpScheme, SerializableP3IpSocketAddress, SerializableP3SocketErrorCode,
    SerializableP3TcpChunk, SerializableP3UdpDatagram, SerializableResponseHeaders,
    SerializableToolOperationTerminal, SerializableToolRpcError, SerializableToolStructuredResult,
};
use golem_common::model::oplog::{
    AttributeMap, DurableFunctionType, HostRequestEntityInvocation,
    HostRequestGolemToolInvocationRejected, HostRequestNoInput, HostRequestP3HttpClientSend,
    HostRequestP3SocketsUdpSend, HostRequestSecretReveal, HostResponseEntityInvocation,
    HostResponseP3BlobstoreIncomingValueStream, HostResponseP3HttpClientConsumeBodyChunk,
    HostResponseP3HttpClientConsumeBodyResult, HostResponseP3HttpClientSendResult,
    HostResponseP3KeyvalueIncomingValueStream, HostResponseP3SocketsTcpAcquire,
    HostResponseP3SocketsTcpReceiveChunk, HostResponseP3SocketsTcpSendChunk,
    HostResponseP3SocketsUdpReceive, HostResponseP3SocketsUdpSend, HostResponseSecretRevealed,
    HostStreamKind, LogLevel, OplogPayload,
};
use golem_common::model::oplog::{OplogCursor, OplogRevisionScan, OplogScanAllowance};
use golem_common::model::regions::OplogRegion;
use golem_common::model::tool::{
    CompiledToolBinding, SecretKeyScope, ToolFilesystemAccess, ToolName, ToolProvisionConfig,
    ToolSource,
};
use golem_common::model::{
    AgentFingerprint, AgentId, AgentInvocationPayload, AgentMetadata, AgentStatusRecord,
    RetryConfig, Timestamp, TransactionId,
};
use golem_common::schema::tool::{CommandTree, Tool};
use golem_common::schema::{
    IntoTypedSchemaValue, SchemaGraph, SchemaType, SchemaValue, SecretValuePayload,
};
use golem_service_base::error::worker_executor::StaleCursorReason;
use golem_service_base::model::component::Component;
use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
use prost::Message;
use std::collections::{BTreeMap, HashMap};
use std::sync::RwLock;
use test_r::test;
use uuid::Uuid;

/// The component revision at `start` for a new guest read, from a scan of the retained entries
/// before `start`, as a public read finds it.
async fn scanned_revision(
    oplog_service: &Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    start: OplogIndex,
) -> Result<ComponentRevision, String> {
    let retention = oplog_service
        .retention(owned_agent_id, AgentMode::Durable)
        .await
        .map_err(|error| error.to_string())?;
    find_component_revision_at(
        oplog_service.clone(),
        owned_agent_id,
        AgentMode::Durable,
        retention,
        start,
    )
    .await
    .map_err(|error| error.to_string())
}

#[test]
fn tool_attachment_read_contract_roundtrips() {
    use crate::preview2::golem_api_1_x::oplog;
    use golem_common::base_model::durable_stream::StreamConsumerObservation;
    use golem_common::base_model::oplog::attachment::{
        AcceptedAttachmentWriteEnd, ToolAttachmentId, ToolAttachmentReadObservation,
        ToolAttachmentReadOutcome, ToolAttachmentSlot,
    };
    use golem_common::model::OplogIndex;
    for (outcome, reobserves, payload) in [
        (
            ToolAttachmentReadOutcome::RawBytes {
                end: AcceptedAttachmentWriteEnd(OplogIndex::from_u64(7)),
                offset: 2,
                length: 3,
            },
            None,
            Some(vec![1, 2, 3]),
        ),
        (
            ToolAttachmentReadOutcome::Eof {
                terminal_index: OplogIndex::from_u64(8),
            },
            None,
            None,
        ),
        (
            ToolAttachmentReadOutcome::TypedChunk(AcceptedAttachmentWriteEnd(
                OplogIndex::from_u64(7),
            )),
            Some(OplogIndex::from_u64(9)),
            None,
        ),
    ] {
        let observation = ToolAttachmentReadObservation {
            attachment: ToolAttachmentId {
                creation_start: OplogIndex::from_u64(3),
                slot: ToolAttachmentSlot::Stdout,
            },
            logical_invocation: uuid::Uuid::new_v4().into(),
            observation: StreamConsumerObservation::Guest {
                parent_start_index: Some(OplogIndex::from_u64(8)),
                invocation: None,
            },
            ordinal: 1,
            read_attempt_ordinal: 4,
            outcome,
            reobserves,
        };
        let raw = OplogEntry::ToolAttachmentRead {
            timestamp: Timestamp::now_utc().rounded(),
            entity_parent_start_index: Some(OplogIndex::from_u64(2)),
            observation: Box::new(observation.clone()),
            payload: payload
                .as_ref()
                .map(|bytes| OplogPayload::SerializedInline {
                    bytes: golem_common::serialization::serialize(bytes).unwrap(),
                    cached: None,
                }),
        };
        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            raw.clone().try_into().unwrap();
        let restored = OplogEntry::try_from(proto).unwrap();
        assert_eq!(restored, raw);
        let wire: oplog::OplogEntry = restored.try_into().unwrap();
        assert_eq!(
            golem_common::model::oplog::OplogEnrichmentEntry::try_from(wire).unwrap(),
            raw.clone().into()
        );
        let mut wrong_ownership = raw.clone();
        let OplogEntry::ToolAttachmentRead {
            payload: wrong_payload,
            ..
        } = &mut wrong_ownership
        else {
            unreachable!()
        };
        *wrong_payload = if wrong_payload.is_some() {
            None
        } else {
            Some(OplogPayload::Inline(Box::new(vec![42])))
        };
        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            wrong_ownership.clone().try_into().unwrap();
        assert!(OplogEntry::try_from(proto).is_err());
        let wire: oplog::OplogEntry = wrong_ownership.try_into().unwrap();
        assert!(golem_common::model::oplog::OplogEnrichmentEntry::try_from(wire).is_err());
        if payload.is_some() {
            let mut external = raw.clone();
            let OplogEntry::ToolAttachmentRead { payload, .. } = &mut external else {
                unreachable!()
            };
            *payload = Some(OplogPayload::External {
                payload_id: golem_common::model::oplog::PayloadId::new(),
                md5_hash: vec![3; 16],
                cached: None,
            });
            let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
                external.clone().try_into().unwrap();
            let restored = OplogEntry::try_from(proto).unwrap();
            let wire: oplog::OplogEntry = restored.try_into().unwrap();
            assert_eq!(
                golem_common::model::oplog::OplogEnrichmentEntry::try_from(wire).unwrap(),
                external.into()
            );
        }

        let public = PublicOplogEntry::ToolAttachmentRead(
            golem_common::model::oplog::public_oplog_entry::ToolAttachmentReadParams {
                timestamp: raw.timestamp(),
                observation: observation.into_typed_schema_value().unwrap(),
                payload,
            },
        );
        let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            public.clone().try_into().unwrap();
        assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), public);
        let mut wrong_ownership = public.clone();
        let PublicOplogEntry::ToolAttachmentRead(params) = &mut wrong_ownership else {
            unreachable!()
        };
        params.payload = if params.payload.is_some() {
            None
        } else {
            Some(vec![42])
        };
        let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            wrong_ownership.clone().try_into().unwrap();
        assert!(PublicOplogEntry::try_from(proto).is_err());
        assert!(
            golem_common::model::oplog::OplogEnrichmentEntry::try_from(wrong_ownership).is_err()
        );
        let public_raw =
            golem_common::model::oplog::OplogEnrichmentEntry::try_from(public.clone()).unwrap();
        let golem_common::model::oplog::OplogEnrichmentEntry::Other(
            OplogEntry::ToolAttachmentRead {
                observation: restored_observation,
                payload: restored_payload,
                entity_parent_start_index,
                ..
            },
        ) = public_raw
        else {
            panic!("wrong raw variant")
        };
        assert_eq!(*restored_observation, observation);
        assert_eq!(
            restored_payload
                .map(|payload| golem_common::serialization::serialize(&payload).unwrap()),
            raw_payload(&raw)
        );
        assert_eq!(entity_parent_start_index, None);
        let wire: oplog::PublicOplogEntry = public.clone().try_into().unwrap();
        let oplog::PublicOplogEntry::ToolAttachmentRead(wire) = wire else {
            panic!("wrong public variant")
        };
        let PublicOplogEntry::ToolAttachmentRead(params) = public else {
            unreachable!()
        };
        assert_eq!(
            golem_schema::schema::wit::decode_typed(&wire.observation).unwrap(),
            params.observation
        );
        assert_eq!(wire.payload, params.payload);
    }

    fn raw_payload(entry: &OplogEntry) -> Option<Vec<u8>> {
        match entry {
            OplogEntry::ToolAttachmentRead { payload, .. } => payload
                .as_ref()
                .map(|payload| golem_common::serialization::serialize(payload).unwrap()),
            _ => unreachable!(),
        }
    }
}

#[test]
fn tool_attachment_read_rejects_invalid_observation_schema() {
    use crate::preview2::golem_api_1_x::oplog;
    let invalid = "not an attachment observation"
        .into_typed_schema_value()
        .unwrap();
    let public = golem_api_grpc::proto::golem::worker::OplogEntry {
        entry: Some(
            golem_api_grpc::proto::golem::worker::oplog_entry::Entry::ToolAttachmentRead(
                golem_api_grpc::proto::golem::worker::ToolAttachmentReadParameters {
                    timestamp: Some(Timestamp::now_utc().into()),
                    observation: Some(invalid.clone().try_into().unwrap()),
                    payload: None,
                },
            ),
        ),
    };
    assert!(PublicOplogEntry::try_from(public).is_err());
    let raw_proto = golem_api_grpc::proto::golem::worker::RawOplogEntry {
        timestamp: Some(Timestamp::now_utc().into()),
        entity_parent_start_index: None,
        entry: Some(
            golem_api_grpc::proto::golem::worker::raw_oplog_entry::Entry::ToolAttachmentRead(
                golem_api_grpc::proto::golem::worker::RawToolAttachmentReadParameters {
                    observation: Some(invalid.clone().try_into().unwrap()),
                    payload: None,
                },
            ),
        ),
    };
    assert!(OplogEntry::try_from(raw_proto).is_err());
    let raw = oplog::OplogEntry::ToolAttachmentRead(oplog::RawToolAttachmentReadParameters {
        timestamp: crate::wasi_oplog::time::timestamp_to_instant(Timestamp::now_utc()),
        entity_parent_start_index: None,
        observation: golem_schema::schema::wit::encode_typed(&invalid).unwrap(),
        payload: None,
    });
    assert!(golem_common::model::oplog::OplogEnrichmentEntry::try_from(raw).is_err());
}

#[test]
fn stream_terminal_public_wit_preserves_terminal_payloads() {
    use crate::preview2::golem_api_1_x::oplog;
    use golem_common::model::durable_stream::{
        LocalStreamId, StreamError, StreamOffset, StreamTerminal, StreamTerminalAuthor,
        StreamTerminalOrigin, StreamTerminalRecord,
    };
    let declared = (17u32, "declared failure".to_string())
        .into_typed_schema_value()
        .unwrap();
    for (origin, terminal) in [
        StreamTerminal::Finished,
        StreamTerminal::Failed(StreamError::Failed(Box::new(declared))),
        StreamTerminal::Failed(StreamError::Trapped("guest trap".into())),
        StreamTerminal::Failed(StreamError::Interrupted("session deleted".into())),
        StreamTerminal::Failed(StreamError::ResourceExhausted("retention limit".into())),
        StreamTerminal::ConsumerCancelled {
            details: Some("reader dropped".into()),
        },
    ]
    .into_iter()
    .flat_map(|terminal| {
        [StreamTerminalOrigin::Source, StreamTerminalOrigin::Control]
            .map(|origin| (origin, terminal.clone()))
    }) {
        let record = StreamTerminalRecord {
            format_version: 1,
            stream_id: LocalStreamId(OplogIndex::from_u64(4)),
            sequence: 3,
            offset: StreamOffset::new(OplogIndex::from_u64(8), 0),
            authored_by: StreamTerminalAuthor::Host,
            origin,
            terminal,
        }
        .into_typed_schema_value()
        .unwrap();
        let public = PublicOplogEntry::StreamTerminal(StreamTerminalParams {
            timestamp: Timestamp::now_utc().rounded(),
            record: record.clone(),
        });
        let wire: oplog::PublicOplogEntry = public.try_into().unwrap();
        let oplog::PublicOplogEntry::StreamTerminal(wire) = wire else {
            panic!("wrong public variant")
        };
        assert_eq!(
            golem_schema::schema::wit::decode_typed(&wire.record).unwrap(),
            record
        );
    }
}

#[test]
fn invocation_return_and_both_finished_results_survive_wit_roundtrips() {
    use crate::preview2::golem_api_1_x::oplog;
    use golem_common::model::oplog::{FinishedResult, ReturnedValue};
    let invocation_id = Uuid::from_u128(42).into();
    let returned = ReturnedValue {
        value: vec![7, 3, 19],
        stream_bindings: vec![],
    };
    let entries = [
        OplogEntry::AgentInvocationReturned {
            timestamp: Timestamp::from(900),
            invocation_id,
            result: OplogPayload::SerializedInline {
                bytes: golem_common::serialization::serialize(&returned).unwrap(),
                cached: None,
            },
            method_name: Some("optional-stream".into()),
            component_revision: ComponentRevision::INITIAL,
        },
        OplogEntry::AgentInvocationFinished {
            timestamp: Timestamp::from(1_000),
            invocation_id,
            result: FinishedResult::Returned(OplogIndex::from_u64(7)),
            method_name: Some("optional-stream".into()),
            consumed_fuel: 19,
            component_revision: ComponentRevision::INITIAL,
            awaits_settlement: false,
            tool_contract: None,
        },
        OplogEntry::AgentInvocationFinished {
            timestamp: Timestamp::from(1_000),
            invocation_id,
            result: FinishedResult::Payload(OplogPayload::SerializedInline {
                bytes: golem_common::serialization::serialize(
                    &golem_common::model::RecordedInvocationResult::Other(
                        AgentInvocationResult::AgentInitialization,
                    ),
                )
                .unwrap(),
                cached: None,
            }),
            method_name: None,
            consumed_fuel: 23,
            component_revision: ComponentRevision::INITIAL,
            awaits_settlement: false,
            tool_contract: None,
        },
    ];
    for entry in entries {
        let wire: oplog::OplogEntry = entry.clone().try_into().unwrap();
        let restored = golem_common::model::oplog::OplogEnrichmentEntry::try_from(wire).unwrap();
        assert_eq!(restored, entry.into());
    }
    let entry = PublicOplogEntry::AgentInvocationReturned(
        golem_common::model::oplog::public_oplog_entry::AgentInvocationReturnedParams {
            timestamp: Timestamp::from(900),
            invocation_id,
            result: returned.into_typed_schema_value().unwrap(),
            method_name: Some("optional-stream".into()),
            component_revision: ComponentRevision::INITIAL,
        },
    );
    let wire: oplog::PublicOplogEntry = entry.clone().try_into().unwrap();
    let oplog::PublicOplogEntry::AgentInvocationReturned(wire) = wire else {
        panic!("expected invocation return")
    };
    let PublicOplogEntry::AgentInvocationReturned(expected) = entry else {
        unreachable!()
    };
    assert_eq!(
        golem_schema::schema::wit::decode_typed(&wire.result).unwrap(),
        expected.result
    );
    assert_eq!(wire.method_name, expected.method_name);
    assert_eq!(wire.component_revision, expected.component_revision.get());
    assert_eq!(Uuid::from(wire.invocation_id), expected.invocation_id.0);
}

/// An oplog processor receives the raw invocation terminals, and `enrich-oplog-entries` turns
/// them back into public entries, so both directions keep `awaits_settlement`.
#[test]
fn invocation_terminals_keep_awaits_settlement_through_raw_wit_roundtrips() {
    use crate::preview2::golem_api_1_x::oplog;
    use golem_common::model::oplog::{AgentError, FinishedResult};
    let invocation_id = Uuid::from_u128(42).into();
    for awaits_settlement in [false, true] {
        let entries = [
            OplogEntry::AgentInvocationFinished {
                timestamp: Timestamp::from(1_000),
                invocation_id,
                result: FinishedResult::Returned(OplogIndex::from_u64(7)),
                method_name: Some("stream".into()),
                consumed_fuel: 19,
                component_revision: ComponentRevision::INITIAL,
                awaits_settlement,
                tool_contract: None,
            },
            OplogEntry::AgentInvocationFailed {
                timestamp: Timestamp::from(1_000),
                entity_parent_start_index: None,
                invocation_id,
                error: AgentError::InternalError("stream failed".to_string()),
                start_index: OplogIndex::from_u64(3),
                awaits_settlement,
            },
        ];
        for entry in entries {
            let wire: oplog::OplogEntry = entry.clone().try_into().unwrap();
            let restored =
                golem_common::model::oplog::OplogEnrichmentEntry::try_from(wire).unwrap();
            assert_eq!(
                restored,
                entry.into(),
                "awaits_settlement: {awaits_settlement}"
            );
        }
    }
}

#[test]
fn raw_stream_telemetry_survives_uncached_payload_roundtrips() {
    use crate::preview2::golem_api_1_x::oplog;
    use golem_common::model::durable_stream::StreamTerminalOrigin;
    use golem_common::model::oplog::{
        DurableStreamEventSummary as Summary, DurableStreamOutcome as Outcome,
        DurableStreamTerminalOutcome as TerminalOutcome, PayloadId,
    };

    for (external, origin) in [false, true].into_iter().flat_map(|external| {
        [StreamTerminalOrigin::Source, StreamTerminalOrigin::Control]
            .map(|origin| (external, origin))
    }) {
        macro_rules! entry {
            ($variant:ident, $summary:expr $(, $field:ident: $value:expr)?) => {
                OplogEntry::$variant {
                    timestamp: Timestamp::now_utc().rounded(),
                    entity_parent_start_index: None,
                    summary: $summary,
                    record: if external {
                        OplogPayload::External {
                            payload_id: PayloadId::new(),
                            md5_hash: vec![3; 16],
                            cached: None,
                        }
                    } else {
                        OplogPayload::SerializedInline {
                            bytes: vec![0xff, 0x01],
                            cached: None,
                        }
                    },
                    $($field: $value,)?
                }
            };
        }
        let entries = [
            entry!(StreamRegistered, Some(Summary::Registered)),
            entry!(StreamItems, Some(Summary::Items { item_count: 3 })),
            entry!(
                StreamTerminal,
                Some(Summary::Terminal {
                    outcome: TerminalOutcome::Finished,
                    origin,
                })
            ),
            entry!(
                StreamTerminal,
                Some(Summary::Terminal {
                    outcome: TerminalOutcome::Failed,
                    origin,
                })
            ),
            entry!(
                StreamTerminal,
                Some(Summary::Terminal {
                    outcome: TerminalOutcome::ConsumerCancelled,
                    origin,
                })
            ),
            entry!(
                StreamSession,
                Some(Summary::SessionFinished {
                    outcome: Outcome::Error
                }),
                tool_contract: Some(OplogIndex::from_u64(41))
            ),
            entry!(
                StreamSession,
                Some(Summary::SessionFinished {
                    outcome: Outcome::Success
                }),
                tool_contract: None
            ),
            entry!(
                StreamSession,
                Some(Summary::SessionCancellation),
                tool_contract: None
            ),
            entry!(
                StreamSession,
                Some(Summary::SessionExpired),
                tool_contract: None
            ),
            entry!(StreamSession, None, tool_contract: None),
        ];
        for entry in entries {
            let bytes = golem_common::serialization::serialize(&entry).unwrap();
            let stored: OplogEntry = golem_common::serialization::deserialize(&bytes).unwrap();
            let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
                stored.try_into().unwrap();
            let stored = OplogEntry::try_from(proto).unwrap();
            let wire: oplog::OplogEntry = stored.try_into().unwrap();
            let restored =
                golem_common::model::oplog::OplogEnrichmentEntry::try_from(wire).unwrap();
            assert_eq!(restored, entry.into());
        }
    }
}

#[test]
fn tool_result_contracts_and_references_survive_wit_roundtrip() {
    use crate::preview2::golem_api_1_x::oplog;
    use golem_common::model::oplog::{FinishedResult, ToolResultContract};

    let timestamp = Timestamp::now_utc().rounded();
    let tool_contract = Some(OplogIndex::from_u64(41));
    let contract = ToolResultContract { result: None };
    for entry in [
        OplogEntry::ToolResultContract {
            timestamp,
            digest: contract.digest().unwrap(),
            contract: OplogPayload::SerializedInline {
                bytes: golem_common::serialization::serialize(&contract).unwrap(),
                cached: None,
            },
        },
        OplogEntry::Start {
            timestamp,
            parent_start_index: None,
            function_name: HostFunctionName::Custom("admission".into()),
            invocation_id: None,
            observational_owner: None,
            request: None,
            durable_function_type: DurableFunctionType::ReadLocal,
            span_started: None,
            denial: None,
            tool_contract: tool_contract.map(Box::new),
            creation_record: None,
        },
        OplogEntry::End {
            timestamp,
            start_index: OplogIndex::from_u64(42),
            response: None,
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
            tool_contract,
        },
        OplogEntry::AgentInvocationFinished {
            timestamp,
            invocation_id: golem_common::model::InvocationId::new(),
            result: FinishedResult::Returned(OplogIndex::from_u64(43)),
            method_name: None,
            consumed_fuel: 0,
            component_revision: ComponentRevision::INITIAL,
            awaits_settlement: false,
            tool_contract,
        },
    ] {
        let wire: oplog::OplogEntry = entry.clone().try_into().unwrap();
        assert_eq!(
            golem_common::model::oplog::OplogEnrichmentEntry::try_from(wire).unwrap(),
            entry.into()
        );
    }
}

#[test]
fn raw_log_trace_context_survives_wit_roundtrip() {
    use crate::preview2::golem_api_1_x::oplog;
    use golem_common::model::invocation_context::TraceId;
    use golem_common::model::oplog::LogTraceContext;

    for trace_context in [
        None,
        Some(LogTraceContext {
            trace_id: TraceId::from_string("00112233445566778899aabbccddeeff").unwrap(),
            span_id: SpanId::from_string("0123456789abcdef").unwrap(),
        }),
    ] {
        let entry = OplogEntry::Log {
            timestamp: Timestamp::now_utc().rounded(),
            invocation: None,
            parent_start_index: None,
            level: LogLevel::Stdout,
            context: "context".to_string(),
            message: "buffered output".to_string(),
            trace_context,
        };
        let wire: oplog::OplogEntry = entry.clone().try_into().unwrap();
        assert_eq!(
            golem_common::model::oplog::OplogEnrichmentEntry::try_from(wire).unwrap(),
            entry.into()
        );
    }
}

fn span_closed(
    entity_parent_start_index: Option<OplogIndex>,
    resource_start_index: OplogIndex,
) -> OplogEntry {
    let timestamp = Timestamp::now_utc().rounded();
    OplogEntry::SpanClosed {
        timestamp,
        entity_parent_start_index,
        resource_start_index: Some(resource_start_index),
        span_finished: SpanFinished {
            span_id: SpanId::generate(),
            finished_at: timestamp,
            outcome: SpanOutcome::Completed,
        },
    }
}

#[test]
fn raw_span_closed_survives_wit_roundtrip() {
    use crate::preview2::golem_api_1_x::oplog;

    for entity_parent_start_index in [None, Some(OplogIndex::from_u64(4))] {
        let entry = span_closed(entity_parent_start_index, OplogIndex::from_u64(9));
        let wire: oplog::OplogEntry = entry.clone().try_into().unwrap();
        assert_eq!(
            golem_common::model::oplog::OplogEnrichmentEntry::try_from(wire).unwrap(),
            entry.into()
        );
    }
}

/// Component service stub for entries whose rendering must not need component
/// metadata (`Start`/`End`/`Cancelled` host call entries).
struct PanicComponentService;

fn test_tool_definition() -> Tool {
    Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree { nodes: Vec::new() },
        schema: SchemaGraph::empty(),
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl ComponentService for PanicComponentService {
    async fn get(
        &self,
        _engine: &wasmtime::Engine,
        _component_id: golem_common::model::component::ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
        panic!("component service must not be used when rendering host call entries")
    }

    async fn get_metadata(
        &self,
        _component_id: golem_common::model::component::ComponentId,
        _forced_revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError> {
        panic!("component service must not be used when rendering host call entries")
    }

    async fn resolve_component(
        &self,
        _component_reference: String,
        _resolving_environment: EnvironmentId,
        _resolving_application: golem_common::model::application::ApplicationId,
        _resolving_account: golem_common::model::account::AccountId,
    ) -> Result<Option<golem_common::model::component::ComponentId>, WorkerExecutorError> {
        panic!("component service must not be used when rendering host call entries")
    }

    async fn all_cached_metadata(&self) -> Vec<Component> {
        Vec::new()
    }

    async fn invalidate_all_metadata_for_environment(&self, _environment_id: EnvironmentId) {}
}

fn test_component_id() -> ComponentId {
    ComponentId(Uuid::from_u128(0xc0))
}

/// The incarnation of the agent that the cursors of the reads of a test name.
fn test_fingerprint() -> AgentFingerprint {
    AgentFingerprint(Uuid::from_u128(0xf1))
}

fn make_agent_metadata(
    agent_id: AgentId,
    created_by: AccountId,
    environment_id: EnvironmentId,
) -> AgentMetadata {
    AgentMetadata {
        standalone_tool: None,
        component_id: Some(test_component_id()),
        agent_type_name: None,
        canonical_key: None,
        agent_id,
        owner_kind: golem_common::model::agent::OwnerKind::ComponentAgent,
        env: vec![],
        environment_id,
        created_by,
        created_by_email: AccountEmail::new("test@golem"),
        config: Vec::new(),
        created_at: Timestamp::now_utc(),
        parent: None,
        last_known_status: AgentStatusRecord::default(),
        constructor_parameters: None,
        fingerprint: AgentFingerprint::new(),
        agent_mode: AgentMode::Durable,
        create_request: golem_common::model::oplog::CreateRequest::new(
            golem_common::model::oplog::CreateRequestKind::GetOrCreate,
            None,
            golem_common::model::caller::Caller::anonymous(),
            &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
        ),
    }
}

#[test]
async fn checkpoint_after_plugin_removal_uses_recorded_source_revision() {
    use golem_common::model::component::PluginInstallationId;
    use golem_common::model::component::PluginPriority;
    use golem_common::model::component_metadata::ComponentMetadata;
    use golem_common::model::plugin_registration::PluginRegistrationId;

    struct RevisionComponentService(Component);

    #[async_trait]
    #[golem_async_trait::region_simple]
    impl ComponentService for RevisionComponentService {
        async fn get(
            &self,
            _engine: &wasmtime::Engine,
            _component_id: ComponentId,
            _component_revision: ComponentRevision,
        ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
            panic!("rendering must not load executable components")
        }

        async fn get_metadata(
            &self,
            component_id: ComponentId,
            forced_revision: Option<ComponentRevision>,
        ) -> Result<Component, WorkerExecutorError> {
            assert_eq!(component_id, self.0.id);
            let mut component = self.0.clone();
            let revision = forced_revision.unwrap();
            if revision != component.revision {
                assert_eq!(revision, ComponentRevision::new(2).unwrap());
                component.revision = revision;
                component.metadata = component
                    .metadata
                    .with_provision_configs(Default::default());
            }
            Ok(component)
        }

        async fn resolve_component(
            &self,
            _component_reference: String,
            _resolving_environment: EnvironmentId,
            _resolving_application: golem_common::model::application::ApplicationId,
            _resolving_account: AccountId,
        ) -> Result<Option<ComponentId>, WorkerExecutorError> {
            panic!("rendering must use the supplied component identity")
        }

        async fn all_cached_metadata(&self) -> Vec<Component> {
            Vec::new()
        }

        async fn invalidate_all_metadata_for_environment(&self, _environment_id: EnvironmentId) {}
    }

    let source_revision = ComponentRevision::INITIAL;
    let updated_revision = ComponentRevision::new(2).unwrap();
    let plugin = InstalledPlugin {
        installation_id: PluginInstallationId::new(),
        installation_name: "test-installation".to_string(),
        environment_plugin_grant_id: Default::default(),
        priority: PluginPriority(0),
        parameters: BTreeMap::from([("mode".to_string(), "full".to_string())]),
        plugin_registration_id: Some(PluginRegistrationId::new()),
        plugin_name: "removed-plugin".to_string(),
        plugin_version: "1.0".to_string(),
        oplog_processor_component_id: Some(ComponentId::new()),
        oplog_processor_component_revision: Some(source_revision),
        installed_by: golem_common::model::account::AccountId::new(),
    };
    let component_id = ComponentId::new();
    let environment_id = EnvironmentId::new();
    let components = Arc::new(RevisionComponentService(Component {
        id: component_id,
        revision: source_revision,
        environment_id,
        component_name: ComponentName("source".to_string()),
        hash: golem_common::model::diff::Hash::empty(),
        application_id: golem_common::model::application::ApplicationId::new(),
        account_id: AccountId::new(),
        account_email: AccountEmail::new("test@golem"),
        application_name: "test-app".parse().unwrap(),
        environment_name: "test-env".parse().unwrap(),
        component_size: 100,
        metadata: ComponentMetadata::from_parts(
            Default::default(),
            Vec::new(),
            Vec::new(),
            BTreeMap::new(),
        )
        .with_provision_configs(BTreeMap::from([(
            "Test".parse().unwrap(),
            golem_common::model::component_metadata::AgentTypeProvisionConfig {
                initial_permissions:
                    golem_common::model::component::AgentTypeInitialPermissions::default_for_recipient(
                        golem_common::model::card::recipient::RecipientPattern::Account {
                            account: AccountEmail::new("test@golem"),
                        },
                    )
                    .to_polymorphic_card(),
                plugins: vec![plugin.clone()],
                env: BTreeMap::new(),
                config: Default::default(),
                files: Vec::new(),
            },
        )])),
        created_at: jiff::Timestamp::now(),
        wasm_hash: golem_common::model::diff::Hash::empty(),
        package_metadata: None,
        object_store_key: String::new(),
    }));
    let owner = OwnedAgentId::new(environment_id, &AgentId::from_parts(7, 1));
    let oplog_service = Arc::new(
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
    let timestamp = Timestamp::from(1_000_u64);
    let update = PublicOplogEntry::from_oplog_entry(
        OplogIndex::from_u64(10),
        OplogEntry::SuccessfulUpdate {
            timestamp,
            target_revision: updated_revision,
            new_component_size: 100,
            new_total_linear_memory_size: None,
            new_active_plugins: Default::default(),
            snapshot_assisted_details: None,
            bootstrap: None,
        },
        oplog_service.clone(),
        components.clone(),
        &owner,
        AgentMode::Durable,
        component_id,
        OwnerKind::ComponentAgent,
        Some(&"Test".parse().unwrap()),
        source_revision,
        ClaimVisibility::Hidden,
        None,
        None,
        &mut UnrestrictedOwnerStarts,
    )
    .await
    .unwrap();
    assert!(
        matches!(update, PublicOplogEntry::SuccessfulUpdate(p) if p.new_active_plugins.is_empty())
    );

    let checkpoint = OplogEntry::OplogProcessorCheckpoint {
        timestamp,
        installation_id: plugin.installation_id,
        source_component_revision: source_revision,
        target_agent_id: AgentId::random_reserved(),
        confirmed_up_to: OplogIndex::from_u64(8),
        sending_up_to: OplogIndex::from_u64(8),
        last_batch_start: OplogIndex::INITIAL,
        delivery: None,
    };
    let public = PublicOplogEntry::from_oplog_entry(
        OplogIndex::from_u64(11),
        checkpoint.clone(),
        oplog_service,
        components,
        &owner,
        AgentMode::Durable,
        component_id,
        OwnerKind::ComponentAgent,
        Some(&"Test".parse().unwrap()),
        updated_revision,
        ClaimVisibility::Hidden,
        None,
        None,
        &mut UnrestrictedOwnerStarts,
    )
    .await
    .unwrap();
    let PublicOplogEntry::OplogProcessorCheckpoint(params) = &public else {
        panic!("expected checkpoint")
    };
    assert_eq!(params.source_component_revision, source_revision);
    assert_eq!(params.plugin.installation_id, plugin.installation_id);
    assert_eq!(params.plugin.plugin_name, plugin.plugin_name);
    // A REST oplog read and `golem agent oplog` show this form, with the installation's
    // parameters. Only the guest functions of `golem:api/oplog` remove them.
    assert_eq!(params.plugin.parameters, plugin.parameters);

    let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
        public.clone().try_into().unwrap();
    assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), public);
    let wit: crate::preview2::golem_api_1_x::oplog::PublicOplogEntry =
        public.clone().try_into().unwrap();
    let crate::preview2::golem_api_1_x::oplog::PublicOplogEntry::OplogProcessorCheckpoint(wit) =
        wit
    else {
        panic!("expected public checkpoint")
    };
    assert_eq!(wit.source_component_revision, u64::from(source_revision));
    let raw: golem_common::model::oplog::OplogEnrichmentEntry = public.try_into().unwrap();
    assert_eq!(raw, checkpoint.clone().into());
    let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
        checkpoint.clone().try_into().unwrap();
    assert_eq!(OplogEntry::try_from(proto).unwrap(), checkpoint);
    let wit: crate::preview2::golem_api_1_x::oplog::OplogEntry =
        checkpoint.clone().try_into().unwrap();
    assert_eq!(
        golem_common::model::oplog::OplogEnrichmentEntry::try_from(wit).unwrap(),
        checkpoint.into()
    );
}

struct ExactRevisionComponentService(Component);

#[async_trait]
#[golem_async_trait::region_simple]
impl ComponentService for ExactRevisionComponentService {
    async fn get(
        &self,
        _engine: &wasmtime::Engine,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
        panic!("enrichment must not load executable components")
    }

    async fn get_metadata(
        &self,
        component_id: ComponentId,
        forced_revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError> {
        assert_eq!(component_id, self.0.id);
        assert_eq!(forced_revision, Some(self.0.revision));
        Ok(self.0.clone())
    }

    async fn resolve_component(
        &self,
        _component_reference: String,
        _resolving_environment: EnvironmentId,
        _resolving_application: golem_common::model::application::ApplicationId,
        _resolving_account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        panic!("enrichment must use the supplied component identity")
    }

    async fn all_cached_metadata(&self) -> Vec<Component> {
        Vec::new()
    }

    async fn invalidate_all_metadata_for_environment(&self, _environment_id: EnvironmentId) {}
}

#[test]
async fn public_oplog_enrichment_uses_authoritative_kind_without_rewriting_create_projection() {
    use golem_common::base_model::component_metadata::{ComponentProvisionConfig, KnownExports};
    use golem_common::model::component::PluginInstallationId;
    use golem_common::model::component_metadata::ComponentMetadata;
    use golem_common::model::oplog::{CreateProjectionParameters, OplogEnrichmentEntry};
    use golem_common::model::plugin_registration::PluginRegistrationId;

    let component_id = ComponentId::new();
    let grant_id = PluginInstallationId::new();
    let revision = ComponentRevision::INITIAL;
    let environment_id = EnvironmentId::new();
    let owner = OwnedAgentId::new(environment_id, &AgentId::random_reserved());
    let components = Arc::new(ExactRevisionComponentService(Component {
        id: component_id,
        revision,
        environment_id,
        component_name: ComponentName("processor".to_string()),
        hash: golem_common::model::diff::Hash::empty(),
        application_id: golem_common::model::application::ApplicationId::new(),
        account_id: AccountId::new(),
        account_email: AccountEmail::new("test@golem"),
        application_name: golem_common::model::application::ApplicationName::try_from("test-app")
            .unwrap(),
        environment_name: golem_common::model::environment::EnvironmentName::try_from("test-env")
            .unwrap(),
        component_size: 100,
        metadata: ComponentMetadata::from_parts(
            KnownExports {
                oplog_processor_interface: Some("golem:api/oplog-processor@1.5.0".to_string()),
                ..Default::default()
            },
            Vec::new(),
            Vec::new(),
            BTreeMap::new(),
        )
        .with_component_provision_config(ComponentProvisionConfig {
            plugins: vec![InstalledPlugin {
                installation_id: grant_id,
                installation_name: "test-installation".to_string(),
                environment_plugin_grant_id: Default::default(),
                priority: golem_common::model::component::PluginPriority(0),
                parameters: BTreeMap::new(),
                plugin_registration_id: Some(PluginRegistrationId::new()),
                plugin_name: "component-plugin".to_string(),
                plugin_version: "1.0".to_string(),
                oplog_processor_component_id: Some(ComponentId::new()),
                oplog_processor_component_revision: Some(revision),
                installed_by: golem_common::model::account::AccountId::new(),
            }],
            ..Default::default()
        }),
        created_at: jiff::Timestamp::now(),
        wasm_hash: golem_common::model::diff::Hash::empty(),
        package_metadata: None,
        object_store_key: String::new(),
    }));
    let oplog_service = Arc::new(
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
    let timestamp = Timestamp::now_utc();
    for owner_kind in [OwnerKind::OplogProcessor] {
        let updated = PublicOplogEntry::from_oplog_entry(
            OplogIndex::INITIAL,
            OplogEntry::SuccessfulUpdate {
                timestamp,
                target_revision: revision,
                new_component_size: 101,
                new_total_linear_memory_size: Some(0),
                new_active_plugins: [grant_id].into_iter().collect(),
                snapshot_assisted_details: None,
                bootstrap: Some(OplogRegion {
                    start: OplogIndex::from_u64(3),
                    end: OplogIndex::from_u64(7),
                }),
            },
            oplog_service.clone(),
            components.clone(),
            &owner,
            AgentMode::Durable,
            component_id,
            owner_kind,
            None,
            revision,
            ClaimVisibility::Hidden,
            None,
            None,
            &mut UnrestrictedOwnerStarts,
        )
        .await
        .unwrap();
        let PublicOplogEntry::SuccessfulUpdate(updated) = updated else {
            panic!("expected update")
        };
        assert!(updated.new_active_plugins.is_empty());
        assert_eq!(
            updated.bootstrap,
            Some(OplogRegion {
                start: OplogIndex::from_u64(3),
                end: OplogIndex::from_u64(7),
            })
        );

        let activated = PublicOplogEntry::from_oplog_entry(
            OplogIndex::INITIAL,
            OplogEntry::ActivatePlugin {
                timestamp,
                installation_id: grant_id,
                requester: Box::new(golem_common::model::caller::Caller::anonymous()),
            },
            oplog_service.clone(),
            components.clone(),
            &owner,
            AgentMode::Durable,
            component_id,
            owner_kind,
            None,
            revision,
            ClaimVisibility::Hidden,
            None,
            None,
            &mut UnrestrictedOwnerStarts,
        )
        .await;
        assert!(activated.is_err());
    }

    let projection = CreateProjectionParameters {
        standalone_tool: None,
        agent_id: AgentId::from_parts(0, 1),
        agent_type_name: None,
        owner_kind: OwnerKind::ComponentAgent,
        agent_mode: AgentMode::Ephemeral,
        component_revision: revision,
        env: vec![("observed".to_string(), "value".to_string())],
        environment_id: EnvironmentId::new(),
        created_by: AccountId::new(),
        parent: Some(owner.agent_id),
        component_size: 73,
        initial_total_linear_memory_size: 41,
        initial_active_plugins: [grant_id].into_iter().collect(),
        local_agent_config: Vec::new(),
        instance_id: Uuid::new_v4(),
        never_live: true,
    };
    let public = PublicOplogEntry::from_enrichment_entry(
        OplogIndex::INITIAL,
        OplogEnrichmentEntry::CreateProjection {
            timestamp,
            parameters: Box::new(projection.clone()),
        },
        oplog_service,
        components,
        &owner,
        AgentMode::Durable,
        component_id,
        OwnerKind::OplogProcessor,
        None,
        ComponentRevision::new(9).unwrap(),
        ClaimVisibility::Hidden,
        None,
        None,
        &mut UnrestrictedOwnerStarts,
    )
    .await
    .unwrap();
    let PublicOplogEntry::Create(public) = public else {
        panic!("expected create")
    };
    assert_eq!(public.timestamp, timestamp);
    assert_eq!(public.agent_id, projection.agent_id);
    assert_eq!(public.owner_kind, projection.owner_kind);
    assert_eq!(public.agent_mode, projection.agent_mode);
    assert_eq!(public.component_revision, projection.component_revision);
    assert_eq!(public.environment_id, projection.environment_id);
    assert_eq!(public.created_by, projection.created_by);
    assert_eq!(public.parent, projection.parent);
    assert_eq!(public.env, projection.env.into_iter().collect());
    assert_eq!(public.component_size, projection.component_size);
    assert_eq!(
        public.initial_total_linear_memory_size,
        projection.initial_total_linear_memory_size
    );
    assert_eq!(public.instance_id, projection.instance_id);
    assert!(public.never_live);
    assert!(public.initial_active_plugins.is_empty());
    let wire = crate::preview2::golem_api_1_x::oplog::PublicOplogEntry::try_from(
        PublicOplogEntry::Create(CreateParams {
            owner_kind: OwnerKind::OplogProcessor,
            ..public
        }),
    )
    .unwrap();
    let crate::preview2::golem_api_1_x::oplog::PublicOplogEntry::Create(wire) = wire else {
        panic!("expected wire create")
    };
    assert!(matches!(
        wire.owner_kind,
        crate::preview2::golem_api_1_x::oplog::OwnerKind::OplogProcessor
    ));
    assert!(wire.never_live);
}

fn default_last_known_status() -> read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord> {
    read_only_lock::arc_swap::ReadOnlyView::new(Arc::new(arc_swap::ArcSwap::from_pointee(
        AgentStatusRecord::default(),
    )))
}

fn default_execution_status(
    agent_mode: AgentMode,
) -> read_only_lock::std::ReadOnlyLock<crate::model::ExecutionStatus> {
    read_only_lock::std::ReadOnlyLock::new(Arc::new(RwLock::new(
        crate::model::ExecutionStatus::Suspended {
            agent_mode,
            timestamp: Timestamp::now_utc(),
        },
    )))
}

fn header_map(key: &str, value: &[u8]) -> HashMap<String, Vec<Vec<u8>>> {
    HashMap::from_iter(vec![(key.to_string(), vec![value.to_vec()])])
}

fn test_entity_activation(entity: &AgentEntity) -> EntityActivation {
    let component_id = golem_common::model::component::ComponentId::new();
    let component_revision = ComponentRevision::new(1).unwrap();
    let deployment_revision = DeploymentRevision::try_from(1_u64).unwrap();
    let executable = ExecutableTarget::new(component_id, component_revision);
    let policy = match entity {
        AgentEntity::Tool(tool_name) => EntityActivationPolicy::Tool {
            implementation_name: tool_name.clone(),
            provision: ToolProvisionConfig::default(),
            mcp_import: None,
            binding: Box::new(CompiledToolBinding {
                deployment_revision,
                release_id: None,
                owner: golem_common::model::tool::ToolBindingOwner::AgentType {
                    agent_type_name: AgentTypeName("Agent".to_string()),
                },
                tool_name: tool_name.clone(),
                version: "1".to_string(),
                metadata_version: "1".to_string(),
                metadata_digest: Default::default(),
                account_id: AccountId::new(),
                account_email: AccountEmail::new("owner@example.com"),
                parameters: NormalizedJsonValue::new(serde_json::json!({})),
                config_keys_readable: Default::default(),
                secret_keys_readable: SecretKeyScope::All,
                secret_keys_revealable: SecretKeyScope::All,
                filesystem_access: ToolFilesystemAccess::Unset,
                source: ToolSource::Component {
                    component_id,
                    component_revision,
                    component_name: ComponentName("tools".to_string()),
                },
                shell: false,
            }),
        },
        AgentEntity::ToolMiddleware(middleware_name) => EntityActivationPolicy::ToolMiddleware {
            middleware_name: middleware_name.clone(),
            provision: ToolProvisionConfig::default(),
            config_keys_readable: Default::default(),
            secret_keys_readable: SecretKeyScope::All,
            secret_keys_revealable: SecretKeyScope::All,
            filesystem_access: ToolFilesystemAccess::Unset,
        },
    };
    EntityActivation::new(
        executable,
        deployment_revision,
        policy,
        FilesystemCapability::Incapable,
    )
    .unwrap()
}

fn test_entity_request(
    owner: &OwnedAgentId,
    entity: AgentEntity,
    call_mode: EntityCallMode,
    operation: Option<EntityInvocationDescriptor>,
    input: TypedSchemaValue,
    env_overlay: golem_common::model::entity::EnvOverlay,
) -> HostRequest {
    let activation = test_entity_activation(&entity);
    let plan = match &entity {
        AgentEntity::Tool(_) => {
            EntityInvocationPlan::new(vec![EntityInvocationPlanLayer::Tool { activation }])
        }
        AgentEntity::ToolMiddleware(_) => EntityInvocationPlan::new(vec![
            EntityInvocationPlanLayer::Middleware {
                activation,
                parameters: TypedSchemaValue::new(
                    SchemaGraph::anonymous(SchemaType::tuple(Vec::new())),
                    SchemaValue::Tuple {
                        elements: Vec::new(),
                    },
                ),
                skip_on_cache_hit: false,
                expected_definition: None,
                presented_definition: None,
                next_effective_definition: test_tool_definition(),
                compatibility: None,
            },
            EntityInvocationPlanLayer::Tool {
                activation: test_entity_activation(&AgentEntity::Tool(
                    ToolName::try_from("test").unwrap(),
                )),
            },
        ]),
    }
    .unwrap();
    let metadata = EntityInvocationRequest {
        entity,
        call_mode,
        operation: operation.unwrap_or_else(|| {
            EntityInvocationDescriptor::Tool(ToolInvocationDescriptor {
                attempt_ordinal: 0,
                command_path: vec!["test".to_string()],
                args: Vec::new(),
                has_stdin: false,
                has_stdout: false,
                declares_stdout: false,
                has_stderr: false,
                declares_stderr: false,
                output_contract: golem_common::model::entity::ToolOutputContract {
                    result: None,
                    errors: Vec::new(),
                },
            })
        }),
        caller: crate::test_callers::agent_caller(owner.agent_id),
        plan: EntityInvocationPlanReference::Root { plan },
        authority_wallet: Vec::new(),
        env_overlay,
    };
    HostRequestEntityInvocation {
        metadata: desert_rust::serialize_to_byte_vec(&metadata).unwrap(),
        input,
        stream_session_idempotency_key: golem_common::model::InvocationId(uuid::Uuid::from_u128(
            601,
        )),
    }
    .into()
}

#[test]
async fn public_oplog_zero_start_reads_from_initial_index() {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage,
            blob_storage,
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 2);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let timestamp = Timestamp::now_utc();
    assert_eq!(
        oplog
            .add(OplogEntry::RecoverySucceeded { timestamp })
            .await
            .unwrap(),
        OplogIndex::INITIAL
    );
    oplog.commit(CommitLevel::Always).await.unwrap();

    let chunk = get_public_oplog_chunk(
        Arc::new(PanicComponentService),
        oplog_service,
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        ComponentRevision::INITIAL,
        OplogIndex::NONE,
        1,
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();

    assert_eq!(chunk.first_index_in_chunk, OplogIndex::INITIAL);
    assert_eq!(chunk.next_oplog_index, OplogIndex::from_u64(2));
    assert_eq!(chunk.entries.len(), 1);
    assert!(matches!(
        chunk.entries[0].entry,
        PublicOplogEntry::RecoverySucceeded(_)
    ));
}

#[test]
async fn public_invocation_terminals_tell_whether_they_await_a_settlement() {
    use crate::preview2::golem_api_1_x::oplog;
    use golem_common::model::InvocationId;
    use golem_common::model::oplog::{AgentError, FinishedResult};

    let oplog_service = Arc::new(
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
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 4);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let agent_oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let finished = |awaits_settlement| OplogEntry::AgentInvocationFinished {
        timestamp: Timestamp::now_utc(),
        invocation_id: InvocationId::new(),
        result: FinishedResult::Payload(OplogPayload::SerializedInline {
            bytes: golem_common::serialization::serialize(
                &golem_common::model::RecordedInvocationResult::Other(
                    AgentInvocationResult::AgentInitialization,
                ),
            )
            .unwrap(),
            cached: None,
        }),
        method_name: None,
        consumed_fuel: 0,
        component_revision: ComponentRevision::INITIAL,
        awaits_settlement,
        tool_contract: None,
    };
    let failed = |awaits_settlement| {
        OplogEntry::agent_invocation_failed(
            None,
            InvocationId::new(),
            AgentError::InternalError("method gave up".to_string()),
            OplogIndex::INITIAL,
            awaits_settlement,
        )
    };
    for entry in [finished(true), finished(false), failed(true), failed(false)] {
        agent_oplog.add(entry).await.unwrap();
    }
    agent_oplog.commit(CommitLevel::Always).await.unwrap();

    let chunk = get_public_oplog_chunk(
        Arc::new(PanicComponentService),
        oplog_service,
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        ComponentRevision::INITIAL,
        OplogIndex::INITIAL,
        4,
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();

    let public: Vec<_> = chunk
        .entries
        .iter()
        .map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationFinished(params) => {
                ("finished", params.awaits_settlement)
            }
            PublicOplogEntry::AgentInvocationFailed(params) => ("failed", params.awaits_settlement),
            entry => panic!("unexpected public entry {entry:?}"),
        })
        .collect();
    assert_eq!(
        public,
        vec![
            ("finished", true),
            ("finished", false),
            ("failed", true),
            ("failed", false)
        ]
    );
    let wit: Vec<_> = chunk
        .entries
        .into_iter()
        .map(|entry| match entry.entry.try_into().unwrap() {
            oplog::PublicOplogEntry::AgentInvocationFinished(params) => params.awaits_settlement,
            oplog::PublicOplogEntry::AgentInvocationFailed(params) => params.awaits_settlement,
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(wit, vec![true, false, true, false]);
}

#[test]
async fn entity_attribution_is_nested_page_independent_and_order_preserving() {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage,
            blob_storage,
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 3);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let agent_entry = oplog
        .add(OplogEntry::remove_retry_policy(
            None,
            None,
            "test-policy".to_string(),
        ))
        .await
        .unwrap();
    let observational_owner = oplog
        .add(OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: None,
            function_name: HostFunctionName::Custom("agent-custom-owner".to_string()),
            invocation_id: None,
            observational_owner: None,
            request: None,
            durable_function_type: DurableFunctionType::WriteLocal,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        })
        .await
        .unwrap();
    let middleware_entity =
        AgentEntity::ToolMiddleware(ToolMiddlewareName::try_from("audit").unwrap());
    let middleware_input = "middleware-input"
        .to_string()
        .into_typed_schema_value()
        .unwrap();
    let middleware_request = test_entity_request(
        &owned_agent_id,
        middleware_entity,
        EntityCallMode::Synchronous,
        None,
        middleware_input.clone(),
        Default::default(),
    );
    let middleware_start = oplog
        .add(OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: None,
            function_name: HostFunctionName::GolemEntityInvoke,
            invocation_id: None,
            observational_owner: None,
            request: Some(OplogPayload::Inline(Box::new(middleware_request))),
            durable_function_type: DurableFunctionType::WriteLocal,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        })
        .await
        .unwrap();

    let interleaved_agent_entry = oplog
        .add(OplogEntry::remove_retry_policy(
            None,
            None,
            "test-policy".to_string(),
        ))
        .await
        .unwrap();
    let agent_span_closed = oplog
        .add(span_closed(None, observational_owner))
        .await
        .unwrap();
    let child_start = oplog
        .add(OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: Some(middleware_start),
            function_name: HostFunctionName::Custom("entity-child".to_string()),
            invocation_id: None,
            observational_owner: None,
            request: Some(OplogPayload::Inline(Box::new(HostRequestNoInput {}.into()))),
            durable_function_type: DurableFunctionType::ReadLocal,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        })
        .await
        .unwrap();

    let tool_entity = AgentEntity::Tool(ToolName::try_from("lookup").unwrap());
    let secret_id = Uuid::from_u128(1);
    let tool_input = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::secret(
            golem_common::schema::schema_type::SecretSpec::default(),
        )),
        SchemaValue::Secret(SecretValuePayload {
            secret_id,
            environment_id: uuid::Uuid::nil().into(),
            owner: golem_schema::schema::schema_value::SecretOwner::Environment,
            config_key: Some(vec!["database".to_string(), "password".to_string()]),
            resolved_at: jiff::Timestamp::new(1_700_000_000, 0).unwrap(),
            category: Some("api-key".to_string()),
        }),
    );
    let tool_request = test_entity_request(
        &owned_agent_id,
        tool_entity,
        EntityCallMode::Asynchronous,
        Some(EntityInvocationDescriptor::Tool(ToolInvocationDescriptor {
            attempt_ordinal: 0,
            command_path: vec!["files".to_string(), "lookup".to_string()],
            args: vec![golem_common::model::card::ToolArgPattern::Positional(
                golem_common::model::card::ToolInvocationValue::Literal(
                    "configured-secret-rendering".into(),
                ),
            )],
            has_stdin: true,
            has_stdout: true,
            declares_stdout: true,
            has_stderr: true,
            declares_stderr: true,
            output_contract: golem_common::model::entity::ToolOutputContract {
                result: None,
                errors: Vec::new(),
            },
        })),
        tool_input.clone(),
        [("COLUMNS".to_string(), "132".to_string())].into(),
    );
    let tool_start = oplog
        .add(OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: Some(child_start),
            function_name: HostFunctionName::GolemEntityInvoke,
            invocation_id: None,
            observational_owner: None,
            request: Some(OplogPayload::Inline(Box::new(tool_request))),
            durable_function_type: DurableFunctionType::WriteLocal,
            span_started: Some(Box::new(SpanStarted {
                span_id: SpanId::generate(),
                trace_id: golem_common::model::invocation_context::TraceId::generate(),
                trace_states: Vec::new(),
                parent_span_id: None,
                links: Vec::new(),
                started_at: Timestamp::now_utc(),
                attributes: AttributeMap(BTreeMap::new()),
                kind: SpanKind::Internal,
            })),
            denial: None,
            creation_record: None,
            tool_contract: None,
        })
        .await
        .unwrap();
    let entity_retry_error = oplog
        .add(OplogEntry::error(
            Some(tool_start),
            golem_common::model::oplog::OplogErrorKind::Invocation,
            Some(uuid::Uuid::from_u128(602).into()),
            golem_common::model::oplog::AgentError::TransientError("entity retry".to_string()),
            agent_entry,
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    let entity_marker = oplog
        .add(OplogEntry::remove_retry_policy(
            Some(tool_start),
            None,
            "test-policy".to_string(),
        ))
        .await
        .unwrap();
    let log_index = oplog
        .add(OplogEntry::Log {
            timestamp: Timestamp::now_utc(),
            invocation: None,
            parent_start_index: Some(tool_start),
            level: LogLevel::Info,
            context: "tool".to_string(),
            message: "entity-attribution-needle".to_string(),
            trace_context: None,
        })
        .await
        .unwrap();
    let stream_frame_index = oplog
        .add(OplogEntry::HostStreamFrame {
            timestamp: Timestamp::now_utc(),
            parent_start_index: tool_start,
            kind: HostStreamKind::P3HttpRequestBody,
            payload: OplogPayload::Inline(Box::new(HostRequestNoInput {}.into())),
        })
        .await
        .unwrap();
    let entity_span_closed = oplog
        .add(span_closed(Some(tool_start), tool_start))
        .await
        .unwrap();

    let reveal_secret_id = Uuid::from_u128(2);
    let reveal_request = HostRequestSecretReveal {
        identity: golem_common::base_model::oplog::secret::SecretStandInIdentity {
            environment_id: owned_agent_id.environment_id,
            owner: golem_schema::schema::schema_value::SecretOwner::Environment,
            secret_id: reveal_secret_id,
        },
        expected_type: SchemaGraph::anonymous(SchemaType::string()),
    };
    let reveal_response = HostResponseSecretRevealed {
        secret_id: reveal_secret_id,
        resolved_at: SerializableDateTime {
            seconds: 1_700_000_002,
            nanoseconds: 0,
        },
        result: Ok(golem_common::model::agent_secret::AgentSecretRevision::INITIAL),
        audit: SecretRevealAudit {
            calling_agent: AgentId::from_parts(7, 4),
            config_key: Some(vec!["database".to_string(), "password".to_string()]),
            timestamp: SerializableDateTime {
                seconds: 1_700_000_003,
                nanoseconds: 0,
            },
        },
    };
    let reveal_request_payload: HostRequest = reveal_request.clone().into();
    let reveal_response_payload: HostResponse = reveal_response.clone().into();
    let (reveal_start, reveal_end) = oplog
        .add_completed_host_call(
            HostFunctionName::GolemSecretsReveal,
            &reveal_request_payload,
            &reveal_response_payload,
            DurableFunctionType::ReadRemote,
            Some(tool_start),
            None,
        )
        .await
        .unwrap();

    let observational_start = oplog
        .add(OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: Some(tool_start),
            function_name: HostFunctionName::Custom("observational-call".to_string()),
            invocation_id: None,
            observational_owner: Some(observational_owner),
            request: None,
            durable_function_type: DurableFunctionType::ReadLocal,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        })
        .await
        .unwrap();
    let observational_log = oplog
        .add(OplogEntry::Log {
            timestamp: Timestamp::now_utc(),
            invocation: None,
            parent_start_index: Some(observational_start),
            level: LogLevel::Info,
            context: "custom".to_string(),
            message: "agent-owned observation".to_string(),
            trace_context: None,
        })
        .await
        .unwrap();
    let observational_end = oplog
        .add(OplogEntry::end(
            observational_start,
            None,
            false,
            None,
            None,
            None,
        ))
        .await
        .unwrap();

    let transaction_start = oplog
        .add(OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: Some(tool_start),
            function_name: HostFunctionName::Custom("transaction".to_string()),
            invocation_id: None,
            observational_owner: None,
            request: None,
            durable_function_type: DurableFunctionType::WriteRemote,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        })
        .await
        .unwrap();
    let transaction_begin = oplog
        .add(OplogEntry::BeginRemoteTransaction {
            timestamp: Timestamp::now_utc(),
            transaction_id: TransactionId::new("entity-transaction".to_string()),
            original_begin_index: transaction_start,
        })
        .await
        .unwrap();
    let transaction_commit = oplog
        .add(OplogEntry::CommittedRemoteTransaction {
            timestamp: Timestamp::now_utc(),
            begin_index: transaction_start,
        })
        .await
        .unwrap();
    let transaction_end = oplog
        .add(OplogEntry::end(
            transaction_start,
            None,
            false,
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    let child_end = oplog
        .add(OplogEntry::end(child_start, None, false, None, None, None))
        .await
        .unwrap();
    let tool_response: HostResponse = HostResponseEntityInvocation {
        terminal: SerializableToolOperationTerminal {
            body_execution: SerializableEntityBodyExecution::Executed,
            result: RecordedToolResult::Success(None),
            admission_refusal: None,
        },
    }
    .into();
    let tool_end = oplog
        .add(OplogEntry::end(
            tool_start,
            Some(OplogPayload::Inline(Box::new(tool_response))),
            false,
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    let completion = oplog
        .add(OplogEntry::completion_delivered(tool_start))
        .await
        .unwrap();

    let rejected_request: HostRequest = HostRequestGolemToolInvocationRejected {
        attempt_ordinal: 0,
        tool_name: "rejected".to_string(),
        command_path: vec!["reject".to_string()],
        input: None,
        input_decode_failure: None,
        has_stdin: false,
        has_stdout: false,
        has_stderr: false,
        call_mode: EntityCallMode::Synchronous,
        error: SerializableToolRpcError::Denied("not allowed".to_string()),
    }
    .into();
    let rejected_start = oplog
        .add(OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: Some(tool_start),
            function_name: HostFunctionName::GolemToolInvocationRejected,
            invocation_id: None,
            observational_owner: None,
            request: Some(OplogPayload::Inline(Box::new(rejected_request))),
            durable_function_type: DurableFunctionType::WriteLocal,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        })
        .await
        .unwrap();
    let rejected_end = oplog
        .add(OplogEntry::end(
            rejected_start,
            None,
            false,
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    let middleware_end = oplog
        .add(OplogEntry::end(
            middleware_start,
            None,
            false,
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    let final_log = oplog
        .add(OplogEntry::Log {
            timestamp: Timestamp::now_utc(),
            invocation: None,
            parent_start_index: Some(tool_start),
            level: LogLevel::Info,
            context: "tool".to_string(),
            message: "last-entity-attribution-needle".to_string(),
            trace_context: None,
        })
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    let components: Arc<dyn ComponentService> = Arc::new(PanicComponentService);
    let chunk = get_public_oplog_chunk(
        components.clone(),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        ComponentRevision::INITIAL,
        OplogIndex::INITIAL,
        final_log.as_u64() as usize,
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();
    let expected_order = (agent_entry.as_u64()..=final_log.as_u64())
        .map(OplogIndex::from_u64)
        .collect::<Vec<_>>();
    assert_eq!(
        chunk
            .entries
            .iter()
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>(),
        expected_order
    );
    assert!(matches!(
        chunk.entries[agent_entry.as_u64() as usize - 1].attribution,
        PublicOplogEntryAttribution::Agent(_)
    ));
    assert!(matches!(
        chunk.entries[interleaved_agent_entry.as_u64() as usize - 1].attribution,
        PublicOplogEntryAttribution::Agent(_)
    ));
    for index in [
        observational_owner,
        observational_start,
        observational_log,
        observational_end,
        agent_span_closed,
    ] {
        assert!(matches!(
            chunk.entries[index.as_u64() as usize - 1].attribution,
            PublicOplogEntryAttribution::Agent(_)
        ));
    }

    let middleware = &chunk.entries[middleware_start.as_u64() as usize - 1];
    let PublicOplogEntryAttribution::Entity(middleware_context) = &middleware.attribution else {
        panic!("middleware Start must be entity-attributed");
    };
    assert_eq!(middleware_context.invocation.entity.name, "audit");
    assert_eq!(middleware_context.invocation.start_index, middleware_start);
    assert!(middleware_context.ancestors.is_empty());
    let PublicOplogEntry::Start(middleware_params) = &middleware.entry else {
        panic!("expected middleware Start");
    };
    assert_eq!(middleware_params.request.as_ref(), Some(&middleware_input));

    for index in [
        tool_start,
        entity_retry_error,
        entity_marker,
        log_index,
        stream_frame_index,
        entity_span_closed,
        reveal_start,
        reveal_end,
        transaction_start,
        transaction_begin,
        transaction_commit,
        transaction_end,
        tool_end,
        completion,
        final_log,
    ] {
        let entry = &chunk.entries[index.as_u64() as usize - 1];
        let PublicOplogEntryAttribution::Entity(context) = &entry.attribution else {
            panic!("entry {index} must be attributed to the nested tool");
        };
        assert_eq!(context.invocation.entity.name, "lookup");
        assert_eq!(context.invocation.start_index, tool_start);
        assert_eq!(
            context.invocation.env_overlay,
            Some([("COLUMNS".to_string(), "132".to_string())].into())
        );
        assert_eq!(context.ancestors.len(), 1);
        assert_eq!(context.ancestors[0].entity.name, "audit");
        assert_eq!(context.ancestors[0].start_index, middleware_start);
        assert_eq!(context.ancestors[0].env_overlay, None);
    }
    for index in [child_start, child_end, middleware_end] {
        let entry = &chunk.entries[index.as_u64() as usize - 1];
        let PublicOplogEntryAttribution::Entity(context) = &entry.attribution else {
            panic!("entry {index} must be attributed to the middleware");
        };
        assert_eq!(context.invocation.start_index, middleware_start);
        assert!(context.ancestors.is_empty());
    }
    for index in [rejected_start, rejected_end] {
        assert!(matches!(
            chunk.entries[index.as_u64() as usize - 1].attribution,
            PublicOplogEntryAttribution::Agent(_)
        ));
    }

    let PublicOplogEntry::SpanClosed(span_closed_params) =
        &chunk.entries[entity_span_closed.as_u64() as usize - 1].entry
    else {
        panic!("expected SpanClosed");
    };
    assert_eq!(span_closed_params.resource_start_index, Some(tool_start));
    assert_eq!(
        span_closed_params.span_finished.outcome,
        PublicSpanOutcome::Completed
    );

    let tool = &chunk.entries[tool_start.as_u64() as usize - 1];
    let PublicOplogEntry::Start(tool_params) = &tool.entry else {
        panic!("expected tool Start");
    };
    assert_eq!(tool_params.request.as_ref(), Some(&tool_input));
    let tool_json = serde_json::to_string(tool).unwrap();
    assert!(tool_json.contains(&secret_id.to_string()));
    assert!(tool_json.contains("database"));
    assert!(tool_json.contains("password"));
    assert!(tool_json.contains("api-key"));
    assert!(tool_json.contains("2023-11-14T22:13:20Z"));
    assert!(!tool_json.contains("secretValue"));
    assert!(!tool_json.contains("configured-secret-rendering"));
    assert!(!tool_json.contains("owner@example.com"));
    assert!(!tool_json.contains("metadata"));

    let PublicOplogEntry::Start(reveal_start_params) =
        &chunk.entries[reveal_start.as_u64() as usize - 1].entry
    else {
        panic!("expected secret reveal Start");
    };
    assert_eq!(
        reveal_start_params.request.as_ref(),
        Some(
            &reveal_request
                .into_typed_schema_value()
                .expect("secret reveal request must be schema-encodable")
        )
    );
    let PublicOplogEntry::End(reveal_end_params) =
        &chunk.entries[reveal_end.as_u64() as usize - 1].entry
    else {
        panic!("expected secret reveal End");
    };
    assert_eq!(
        reveal_end_params.response.as_ref(),
        Some(
            &reveal_response
                .into_typed_schema_value()
                .expect("secret reveal response must be schema-encodable")
        )
    );
    let reveal_json = serde_json::to_string(&[
        &chunk.entries[reveal_start.as_u64() as usize - 1],
        &chunk.entries[reveal_end.as_u64() as usize - 1],
    ])
    .unwrap();
    for safe_metadata in [
        AgentId::from_parts(7, 4).to_string(),
        "database".to_string(),
        "password".to_string(),
        "1700000002".to_string(),
        "1700000003".to_string(),
    ] {
        assert!(
            reveal_json.contains(&safe_metadata),
            "expected {safe_metadata:?} in {reveal_json}"
        );
    }
    assert!(!reveal_json.contains("secretValue"));

    let tool_terminal_entry = &chunk.entries[tool_end.as_u64() as usize - 1];
    let PublicOplogEntry::End(tool_terminal_params) = &tool_terminal_entry.entry else {
        panic!("expected tool End");
    };
    let public_terminal = golem_common::model::oplog::payload::types::PublicToolOperationTerminal {
        body_execution: SerializableEntityBodyExecution::Executed,
        result: Ok(SerializableToolStructuredResult { result: None }),
        admission_refusal: None,
    }
    .into_typed_schema_value()
    .unwrap();
    assert_eq!(
        tool_terminal_params.response.as_ref(),
        Some(&public_terminal)
    );
    assert!(
        !serde_json::to_string(tool_terminal_entry)
            .unwrap()
            .contains("stdout")
    );

    let page = get_public_oplog_chunk(
        components.clone(),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        ComponentRevision::INITIAL,
        log_index,
        1,
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();
    assert_eq!(page.entries.len(), 1);
    let PublicOplogEntryAttribution::Entity(page_context) = &page.entries[0].attribution else {
        panic!("page beginning inside an entity must resolve historical attribution");
    };
    assert_eq!(page_context.invocation.start_index, tool_start);
    assert_eq!(page_context.ancestors[0].start_index, middleware_start);

    let search = search_public_oplog_page(
        components.clone(),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        ComponentRevision::INITIAL,
        OplogIndex::INITIAL,
        PublicOplogPageLimits {
            count: 1,
            max_bytes: 1_000_000,
            max_entry_bytes: 1_000_000,
        },
        "last-entity-attribution-needle",
        ScanBudget::default(),
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();
    let [PublicOplogPageEntry::Included(search_entry)] = &public_page_entries(&search.entries)[..]
    else {
        panic!("expected one included search result");
    };
    assert_eq!(search_entry.oplog_index, final_log);
    let PublicOplogEntryAttribution::Entity(search_context) = &search_entry.attribution else {
        panic!("search result without its Start must retain entity attribution");
    };
    assert_eq!(search_context.invocation.start_index, tool_start);
    assert_eq!(search_context.ancestors[0].start_index, middleware_start);

    // A guest batch that starts inside the nested tool gets the same attribution. The owning
    // `Start` entries of the log entry are outside the batch: the tool, the custom child of the
    // middleware, and the middleware. The batch reads each of them only after its access allows
    // it, and fails at the first one that the access refuses, without reading further owners.
    let nested_tool = |attribution: &PublicOplogEntryAttribution| {
        let PublicOplogEntryAttribution::Entity(context) = attribution else {
            panic!("expected the nested tool, got {attribution:?}");
        };
        (
            context.invocation.start_index,
            context
                .ancestors
                .iter()
                .map(|ancestor| ancestor.start_index)
                .collect::<Vec<_>>(),
        )
    };
    let owners = vec![tool_start, child_start, middleware_start];
    let guest_chunk = async |access: &mut RecordingOwnerStarts| {
        get_guest_oplog_chunk(
            components.clone(),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            log_index,
            None,
            |_| async { Ok(ComponentRevision::INITIAL) },
            1,
            ClaimVisibility::Hidden,
            access,
        )
        .await
    };
    let mut access = RecordingOwnerStarts::default();
    let chunk = guest_chunk(&mut access).await.unwrap();
    assert_eq!(chunk.entries.len(), 1);
    assert_eq!(
        nested_tool(&chunk.entries[0].attribution),
        (tool_start, vec![middleware_start])
    );
    assert_eq!(access.checked, owners);
    let mut access = RecordingOwnerStarts::denying(child_start);
    assert_eq!(
        guest_chunk(&mut access)
            .await
            .err()
            .map(|error| error.to_string()),
        Some(RecordingOwnerStarts::DENIED.to_string())
    );
    assert_eq!(access.checked, vec![tool_start, child_start]);

    let guest_search = async |access: &mut RecordingOwnerStarts| {
        search_guest_oplog(
            components.clone(),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            final_log,
            None,
            1,
            None,
            |_| async { Ok(ComponentRevision::INITIAL) },
            "last-entity-attribution-needle",
            ScanBudget::default(),
            ClaimVisibility::Hidden,
            access,
        )
        .await
    };
    let mut access = RecordingOwnerStarts::default();
    let search = guest_search(&mut access).await.unwrap();
    assert_eq!(search.entries.len(), 1);
    assert_eq!(search.entries[0].oplog_index, final_log);
    assert_eq!(
        nested_tool(&search.entries[0].attribution),
        (tool_start, vec![middleware_start])
    );
    assert_eq!(access.checked, owners);
    let mut access = RecordingOwnerStarts::denying(middleware_start);
    assert_eq!(
        guest_search(&mut access)
            .await
            .err()
            .map(|error| error.to_string()),
        Some(RecordingOwnerStarts::DENIED.to_string())
    );
    assert_eq!(access.checked, owners);

    // Enrichment takes the entries that the guest passes in place of the oplog at their indexes,
    // and reads only the owners outside them.
    let log_entry = oplog_service
        .read_exact(TEST_READ, &owned_agent_id, AgentMode::Durable, log_index, 1)
        .await
        .unwrap()
        .remove(&log_index)
        .unwrap();
    let tool_entry = oplog_service
        .read_exact(
            TEST_READ,
            &owned_agent_id,
            AgentMode::Durable,
            tool_start,
            1,
        )
        .await
        .unwrap()
        .remove(&tool_start)
        .unwrap();
    let entries = vec![
        (
            tool_start.as_u64(),
            golem_common::model::oplog::OplogEnrichmentEntry::Other(tool_entry),
        ),
        (
            log_index.as_u64(),
            golem_common::model::oplog::OplogEnrichmentEntry::Other(log_entry),
        ),
    ];
    let mut access = RecordingOwnerStarts::default();
    let attributions = enrichment_owners(
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        &entries,
        &mut access,
    )
    .await
    .unwrap()
    .into_iter()
    .map(|owner| owner.attribution)
    .collect::<Vec<_>>();
    assert_eq!(
        attributions.iter().map(nested_tool).collect::<Vec<_>>(),
        vec![(tool_start, vec![middleware_start]); 2]
    );
    assert_eq!(access.checked, vec![child_start, middleware_start]);
    let mut access = RecordingOwnerStarts::denying(middleware_start);
    assert_eq!(
        enrichment_owners(
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            &entries,
            &mut access,
        )
        .await
        .err()
        .map(guest_oplog_read_error),
        Some(RecordingOwnerStarts::DENIED.to_string())
    );
}

/// Allows the reads of owning `Start` entries other than `denied`, and records each index that it
/// checks.
#[derive(Default)]
struct RecordingOwnerStarts {
    denied: Option<OplogIndex>,
    checked: Vec<OplogIndex>,
}

impl RecordingOwnerStarts {
    const DENIED: &str = "owner start denied";

    fn denying(index: OplogIndex) -> Self {
        Self {
            denied: Some(index),
            checked: Vec::new(),
        }
    }
}

impl OwnerStartAccess for RecordingOwnerStarts {
    async fn check(&mut self, index: OplogIndex) -> Result<(), String> {
        self.checked.push(index);
        if self.denied == Some(index) {
            Err(Self::DENIED.to_string())
        } else {
            Ok(())
        }
    }
}

/// The attribution of enriched entries does not go back past the retained start, also when the
/// guest passes a `Start` below it: the passed `Start` does not stand in for an entry that the
/// oplog no longer keeps. A tool whose middleware `Start` is below the retained start has no
/// ancestor, and the passed middleware `Start` is attributed to the agent.
#[test]
async fn enrichment_attribution_ignores_a_passed_start_below_the_retained_start() {
    use crate::services::oplog::retention::{RetentionOplogService, advance_oplog_retention};
    use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;

    let key_value_storage = Arc::new(InMemoryKeyValueStorage::new());
    let primary = PrimaryOplogService::new(
        Arc::new(InMemoryIndexedStorage::new()),
        Arc::new(InMemoryBlobStorage::new()),
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let oplog_service: Arc<dyn OplogService> = Arc::new(RetentionOplogService::new(
        Arc::new(primary),
        key_value_storage.clone(),
    ));
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 5);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&agent_id).await,
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, AccountId::new(), environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let entity_start = |parent_start_index, entity| OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index,
        function_name: HostFunctionName::GolemEntityInvoke,
        invocation_id: None,
        observational_owner: None,
        request: Some(OplogPayload::Inline(Box::new(test_entity_request(
            &owned_agent_id,
            entity,
            EntityCallMode::Synchronous,
            None,
            "input".to_string().into_typed_schema_value().unwrap(),
            Default::default(),
        )))),
        durable_function_type: DurableFunctionType::WriteLocal,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    };
    let middleware_start = oplog
        .add(entity_start(
            None,
            AgentEntity::ToolMiddleware(ToolMiddlewareName::try_from("audit").unwrap()),
        ))
        .await
        .unwrap();
    let tool_start = oplog
        .add(entity_start(
            Some(middleware_start),
            AgentEntity::Tool(ToolName::try_from("lookup").unwrap()),
        ))
        .await
        .unwrap();
    let log_index = oplog
        .add(OplogEntry::Log {
            timestamp: Timestamp::now_utc(),
            parent_start_index: Some(tool_start),
            level: LogLevel::Info,
            context: "tool".to_string(),
            message: "retained".to_string(),
            trace_context: None,
            invocation: None,
        })
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    let mut entries = Vec::new();
    for index in [middleware_start, log_index] {
        let entry = oplog_service
            .read_exact(TEST_READ, &owned_agent_id, AgentMode::Durable, index, 1)
            .await
            .unwrap()
            .remove(&index)
            .unwrap();
        entries.push((
            index.as_u64(),
            golem_common::model::oplog::OplogEnrichmentEntry::Other(entry),
        ));
    }
    advance_oplog_retention(
        key_value_storage.as_ref(),
        oplog_service.as_ref(),
        &owned_agent_id,
        AgentMode::Durable,
        tool_start,
    )
    .await
    .unwrap();

    let mut access = RecordingOwnerStarts::default();
    let attributions = enrichment_owners(
        oplog_service,
        &owned_agent_id,
        AgentMode::Durable,
        &entries,
        &mut access,
    )
    .await
    .unwrap()
    .into_iter()
    .map(|owner| owner.attribution)
    .collect::<Vec<_>>();
    assert_eq!(attributions[0], PublicOplogEntryAttribution::agent());
    let PublicOplogEntryAttribution::Entity(context) = &attributions[1] else {
        panic!("the retained log keeps the attribution of its tool, got {attributions:?}");
    };
    assert_eq!(context.invocation.start_index, tool_start);
    assert!(context.ancestors.is_empty(), "{:?}", context.ancestors);
    assert_eq!(access.checked, vec![tool_start]);
}

#[test]
async fn explicit_entity_attribution_rejects_non_start_and_non_entity_anchors() {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage,
            blob_storage,
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 5);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let non_start = oplog.add(OplogEntry::recovery_succeeded()).await.unwrap();
    let non_entity_start = oplog
        .add(OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: None,
            function_name: HostFunctionName::Custom("not-an-entity".to_string()),
            invocation_id: None,
            observational_owner: None,
            request: None,
            durable_function_type: DurableFunctionType::WriteLocal,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        })
        .await
        .unwrap();
    let entity_request = test_entity_request(
        &owned_agent_id,
        AgentEntity::Tool(ToolName::try_from("valid").unwrap()),
        EntityCallMode::Synchronous,
        None,
        "input".to_string().into_typed_schema_value().unwrap(),
        Default::default(),
    );
    let entity_start = oplog
        .add(OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: None,
            function_name: HostFunctionName::GolemEntityInvoke,
            invocation_id: None,
            observational_owner: None,
            request: Some(OplogPayload::Inline(Box::new(entity_request))),
            durable_function_type: DurableFunctionType::WriteLocal,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        })
        .await
        .unwrap();
    let valid = oplog
        .add(OplogEntry::remove_retry_policy(
            Some(entity_start),
            None,
            "test-policy".to_string(),
        ))
        .await
        .unwrap();
    let invalid_non_start = oplog
        .add(OplogEntry::remove_retry_policy(
            Some(non_start),
            None,
            "test-policy".to_string(),
        ))
        .await
        .unwrap();
    let invalid_non_entity = oplog
        .add(OplogEntry::remove_retry_policy(
            Some(non_entity_start),
            None,
            "test-policy".to_string(),
        ))
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    let components: Arc<dyn ComponentService> = Arc::new(PanicComponentService);
    let valid_chunk = get_public_oplog_chunk(
        components.clone(),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        ComponentRevision::INITIAL,
        valid,
        1,
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();
    assert!(matches!(
        valid_chunk.entries[0].attribution,
        PublicOplogEntryAttribution::Entity(_)
    ));

    for (index, expected_error) in [
        (invalid_non_start, "does not reference a Start"),
        (invalid_non_entity, "is not an entity invocation"),
    ] {
        let result = get_public_oplog_chunk(
            components.clone(),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            index,
            1,
            ClaimVisibility::Hidden,
        )
        .await;
        let Err(error) = result else {
            panic!("expected invalid entity attribution at {index} to fail");
        };
        assert!(
            error.to_string().contains(expected_error),
            "expected {expected_error:?}, got {error}"
        );
    }
}

/// Renders P3 host call oplog entries (`P3HttpClientSend`,
/// `P3HttpClientConsumeBody`/`Chunk`, P3 sockets, keyvalue and blobstore
/// streams) through the public oplog API (`Start`/`End`/`Cancelled` entries
/// with typed-schema payloads), round-trips them through the gRPC protobuf
/// conversion used by the `golem worker oplog` transport path, and converts
/// them through the WIT representation used by the in-component oplog API.
#[test]
async fn p3_payloads_render_through_public_oplog_api_and_wit() {
    use golem_common::model::oplog::payload::external_durable_stream::{
        DurableStreamAppendPayload, DurableStreamCheckpoint, DurableStreamError,
        DurableStreamErrorKind, DurableStreamMode, DurableStreamReaderOptions,
        DurableStreamTransport, DurableStreamWriterOptions,
    };
    use golem_common::model::oplog::payload::types::{
        SecretSubstitution, SecretSubstitutionAuth, SecretSubstitutionLocation,
        SerializableWebsocketError, SerializableWebsocketReconstructionPolicy,
    };
    use golem_common::model::oplog::{
        HostRequestDurableStreamAppend, HostRequestDurableStreamRead, HostRequestWebsocketConnect,
        HostResponseDurableStreamAppend, HostResponseDurableStreamRead,
        HostResponseWebsocketConnectResponse, ReplayDivergence, ReplayHostCall, ReplayStep,
    };
    use golem_common::schema::schema_value::SecretOwner;

    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage,
            blob_storage,
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 6);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let substitutions = vec![
        SecretSubstitution {
            environment_id,
            owner: SecretOwner::Environment,
            secret_id: Uuid::from_u128(33),
            path: vec!["stripe".into()],
            revision: 3_u64.try_into().unwrap(),
            location: SecretSubstitutionLocation::Header("authorization".into()),
            auth: Some(SecretSubstitutionAuth::OAuthClientCredentials),
            deployment_revision: Some(12_u64.try_into().unwrap()),
        },
        SecretSubstitution {
            environment_id,
            owner: SecretOwner::Tool {
                tool_name: "not-public".into(),
            },
            secret_id: Uuid::from_u128(77),
            path: vec!["github".into(), "u1".into()],
            revision: 7_u64.try_into().unwrap(),
            location: SecretSubstitutionLocation::Query,
            auth: None,
            deployment_revision: None,
        },
    ];
    let cases: Vec<(HostFunctionName, HostRequest, HostResponse)> = vec![
        (
            HostFunctionName::WebsocketClientConnect,
            HostRequestWebsocketConnect {
                url: "wss://example.com/socket".into(),
                headers: Some(vec![("x-context".into(), "socket".into())]),
                reconstruction_policy:
                    SerializableWebsocketReconstructionPolicy::ReconnectAutomatically,
                substitutions: substitutions.clone(),
                refused: None,
            }
            .into(),
            HostResponseWebsocketConnectResponse {
                result: Err(SerializableWebsocketError::SessionLost),
            }
            .into(),
        ),
        (
            HostFunctionName::GolemAgentDurableStreamReaderRead,
            HostRequestDurableStreamRead {
                resource_id: "reader".into(),
                options: DurableStreamReaderOptions {
                    url: "https://example.com/read".into(),
                    mode: DurableStreamMode::Json,
                    timeout_ms: 91,
                },
                auth: None,
                substitutions: substitutions.clone(),
                checkpoint: DurableStreamCheckpoint {
                    offset: "17".into(),
                    cursor: Some("cursor".into()),
                },
                transport: DurableStreamTransport::Sse,
                content_type: None,
            }
            .into(),
            HostResponseDurableStreamRead {
                result: Err(DurableStreamError::new(
                    DurableStreamErrorKind::Fenced,
                    "read-failed",
                )),
            }
            .into(),
        ),
        (
            HostFunctionName::GolemAgentDurableStreamWriterAppend,
            HostRequestDurableStreamAppend {
                resource_id: "writer".into(),
                options: DurableStreamWriterOptions {
                    url: "https://example.com/write".into(),
                    producer_id: "producer".into(),
                    producer_epoch: 19,
                    timeout_ms: 92,
                    content_type: "application/json".into(),
                },
                auth: None,
                substitutions: substitutions.clone(),
                payload: DurableStreamAppendPayload::Json(vec!["1".into()]),
                sequence: 31,
                close: true,
            }
            .into(),
            HostResponseDurableStreamAppend {
                result: Err(DurableStreamError::new(
                    DurableStreamErrorKind::Fenced,
                    "append-failed",
                )),
            }
            .into(),
        ),
        (
            HostFunctionName::P3HttpClientSend,
            HostRequestP3HttpClientSend {
                request: SerializableP3HttpClientSend {
                    method: SerializableHttpMethod::Post,
                    scheme: Some(SerializableP3HttpScheme::Https),
                    authority: Some("example.com".to_string()),
                    path_with_query: Some("/things?q=1".to_string()),
                    headers: header_map("content-type", b"application/json"),
                    substitutions: substitutions.clone(),
                    options: Some(SerializableP3HttpRequestOptions {
                        connect_timeout_nanos: Some(1_000_000_000),
                        first_byte_timeout_nanos: None,
                        between_bytes_timeout_nanos: None,
                    }),
                },
            }
            .into(),
            HostResponseP3HttpClientSendResult {
                result: SerializableP3HttpClientSendResult::SuccessWithRecordedRequestBody {
                    headers: SerializableResponseHeaders {
                        status: 200,
                        headers: header_map("content-length", b"123"),
                    },
                    recording_complete_at_end: true,
                },
            }
            .into(),
        ),
        (
            HostFunctionName::P3HttpClientSend,
            HostRequestP3HttpClientSend {
                request: SerializableP3HttpClientSend {
                    method: SerializableHttpMethod::Get,
                    scheme: Some(SerializableP3HttpScheme::Http),
                    authority: Some("localhost:9999".to_string()),
                    path_with_query: None,
                    headers: HashMap::new(),
                    options: None,
                    substitutions: Vec::new(),
                },
            }
            .into(),
            HostResponseP3HttpClientSendResult {
                result: SerializableP3HttpClientSendResult::HttpError(
                    SerializableHttpErrorCode::ConnectionRefused,
                ),
            }
            .into(),
        ),
        (
            HostFunctionName::P3HttpClientConsumeBody,
            HostRequestNoInput {}.into(),
            HostResponseP3HttpClientConsumeBodyResult {
                result: SerializableP3HttpConsumeBodyResult::Trailers(Some(header_map(
                    "x-trailer",
                    b"trailer-value",
                ))),
            }
            .into(),
        ),
        (
            HostFunctionName::P3HttpClientConsumeBodyChunk,
            HostRequestNoInput {}.into(),
            HostResponseP3HttpClientConsumeBodyChunk {
                chunk: SerializableP3HttpBodyChunk::Data(vec![1, 2, 3, 4]),
            }
            .into(),
        ),
        (
            HostFunctionName::P3SocketsTypesUdpSocketSend,
            HostRequestP3SocketsUdpSend {
                remote_address: Some(SerializableP3IpSocketAddress {
                    address: SerializableIpAddress::IPv4 {
                        address: [127, 0, 0, 1],
                    },
                    port: 9000,
                    flow_info: None,
                    scope_id: None,
                }),
            }
            .into(),
            HostResponseP3SocketsUdpSend {
                result: Ok(()),
                endpoint: None,
            }
            .into(),
        ),
        (
            HostFunctionName::P3SocketsTypesUdpSocketReceive,
            HostRequestNoInput {}.into(),
            HostResponseP3SocketsUdpReceive {
                result: Ok(SerializableP3UdpDatagram {
                    data: vec![4, 5, 6],
                    remote_address: SerializableP3IpSocketAddress {
                        address: SerializableIpAddress::IPv6 {
                            address: [0, 0, 0, 0, 0, 0, 0, 1],
                        },
                        port: 4242,
                        flow_info: Some(1),
                        scope_id: Some(2),
                    },
                }),
                endpoint: None,
            }
            .into(),
        ),
        (
            HostFunctionName::P3SocketsTypesTcpSocketReceiveChunk,
            HostRequestNoInput {}.into(),
            HostResponseP3SocketsTcpReceiveChunk {
                chunk: SerializableP3TcpChunk::Data(vec![7, 8, 9]),
            }
            .into(),
        ),
        (
            HostFunctionName::P3SocketsTypesTcpSocketSendChunk,
            HostRequestNoInput {}.into(),
            HostResponseP3SocketsTcpSendChunk { result: Ok(4096) }.into(),
        ),
        (
            HostFunctionName::P3SocketsTypesTcpSocketSendAcquire,
            HostRequestNoInput {}.into(),
            HostResponseP3SocketsTcpAcquire {
                result: Err(SerializableP3SocketErrorCode::ConnectionReset),
            }
            .into(),
        ),
        (
            HostFunctionName::P3KeyvalueTypesIncomingValueConsumeAsync,
            HostRequestNoInput {}.into(),
            HostResponseP3KeyvalueIncomingValueStream {
                contents: b"kv-value".to_vec(),
            }
            .into(),
        ),
        (
            HostFunctionName::P3BlobstoreTypesIncomingValueConsumeAsync,
            HostRequestNoInput {}.into(),
            HostResponseP3BlobstoreIncomingValueStream {
                contents: b"blob-value".to_vec(),
            }
            .into(),
        ),
    ];

    let mut expected_starts: BTreeMap<OplogIndex, (String, TypedSchemaValue)> = BTreeMap::new();
    let mut expected_ends: BTreeMap<OplogIndex, TypedSchemaValue> = BTreeMap::new();
    let mut expected_egress = BTreeMap::new();

    for (function_name, request, response) in cases {
        let expected_name = function_name.to_string();
        let expected_request =
            golem_common::model::oplog::payload::public_egress::host_request_to_public_value(
                request.clone(),
                None,
            )
            .unwrap();
        let egress = matches!(
            function_name,
            HostFunctionName::P3HttpClientSend
                | HostFunctionName::WebsocketClientConnect
                | HostFunctionName::GolemAgentDurableStreamReaderRead
                | HostFunctionName::GolemAgentDurableStreamWriterAppend
        );
        let expected_value = egress.then(|| {
            let mut value = request
                .clone()
                .into_typed_schema_value()
                .unwrap()
                .value()
                .clone();
            let SchemaValue::Record { fields } = &mut value else {
                panic!("expected raw record")
            };
            let field = if function_name == HostFunctionName::P3HttpClientSend {
                let SchemaValue::Record { fields } = &mut fields[0] else {
                    panic!("expected nested HTTP request")
                };
                &mut fields[6]
            } else {
                &mut fields[3]
            };
            if matches!(field, SchemaValue::List { elements } if !elements.is_empty()) {
                *field = SchemaValue::List {
                    elements: vec![
                        SchemaValue::String("‹secret stripe r3›".into()),
                        SchemaValue::String("‹secret github.u1 r7›".into()),
                    ],
                };
            }
            value
        });
        let expected_response = response.clone().into_typed_schema_value().unwrap();
        let (start_idx, end_idx) = oplog
            .add_completed_host_call(
                function_name,
                &request,
                &response,
                DurableFunctionType::WriteRemote,
                None,
                None,
            )
            .await
            .unwrap();
        expected_starts.insert(start_idx, (expected_name, expected_request));
        expected_ends.insert(end_idx, expected_response);
        if let Some(value) = expected_value {
            expected_egress.insert(start_idx, value);
        }
    }

    // Generic entity calls already carry a self-contained typed terminal. The public oplog must
    // expose that terminal directly rather than schema-encoding a TypedSchemaValue inside another
    // TypedSchemaValue, which exceeds protobuf's recursion limit for realistic tool terminals.
    let entity_input = "entity-input"
        .to_string()
        .into_typed_schema_value()
        .unwrap();
    let entity_request: HostRequest = HostRequestEntityInvocation {
        metadata: vec![1, 2, 3],
        input: entity_input.clone(),
        stream_session_idempotency_key: golem_common::model::InvocationId(uuid::Uuid::from_u128(
            601,
        )),
    }
    .into();
    let entity_response: HostResponse = HostResponseEntityInvocation {
        terminal: SerializableToolOperationTerminal {
            body_execution: SerializableEntityBodyExecution::Executed,
            result: RecordedToolResult::Success(None),
            admission_refusal: None,
        },
    }
    .into();
    let (entity_start_idx, entity_end_idx) = oplog
        .add_completed_host_call(
            HostFunctionName::GolemEntityInvoke,
            &entity_request,
            &entity_response,
            DurableFunctionType::WriteLocal,
            None,
            None,
        )
        .await
        .unwrap();
    expected_starts.insert(
        entity_start_idx,
        (
            HostFunctionName::GolemEntityInvoke.to_string(),
            entity_input,
        ),
    );
    expected_ends.insert(
        entity_end_idx,
        golem_common::model::oplog::types::PublicToolOperationTerminal {
            body_execution: SerializableEntityBodyExecution::Executed,
            result: Ok(SerializableToolStructuredResult { result: None }),
            admission_refusal: None,
        }
        .into_typed_schema_value()
        .unwrap(),
    );

    let mut input_type = SchemaType::string();
    let mut input_value = SchemaValue::String("nested MCP input".into());
    for _ in 0..20 {
        input_type = SchemaType::list(input_type);
        input_value = SchemaValue::List {
            elements: vec![input_value],
        };
    }
    let input = TypedSchemaValue::new(SchemaGraph::anonymous(input_type), input_value);
    let request: HostRequest = golem_common::model::oplog::HostRequestMcpToolCall {
        input: input.clone(),
    }
    .into();
    let response: HostResponse = golem_common::model::oplog::HostResponseMcpToolCall {
        result: Ok(b"{\"content\":[]}".to_vec()),
    }
    .into();
    let expected_response = response.clone().into_typed_schema_value().unwrap();
    let (start, end) = oplog
        .add_completed_host_call(
            HostFunctionName::McpToolCall,
            &request,
            &response,
            DurableFunctionType::WriteRemote,
            None,
            None,
        )
        .await
        .unwrap();
    expected_starts.insert(start, (HostFunctionName::McpToolCall.to_string(), input));
    expected_ends.insert(end, expected_response);

    // A host call terminated by `Cancelled` instead of `End`: a standalone
    // `Start` for a consume-body-chunk call, cancelled with a matching
    // partial P3 payload — the sequence the executor emits when a durable
    // call is cancelled mid-flight.
    let cancelled_request: HostRequest = HostRequestNoInput {}.into();
    let expected_cancelled_request = cancelled_request.clone().into_typed_schema_value().unwrap();
    let cancelled_request_payload = oplog_service
        .upload_payload(&owned_agent_id, AgentMode::Durable, &cancelled_request)
        .await
        .unwrap();
    let cancelled_start_index = oplog
        .add(OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: None,
            function_name: HostFunctionName::P3HttpClientConsumeBodyChunk,
            invocation_id: None,
            observational_owner: None,
            request: Some(cancelled_request_payload),
            durable_function_type: DurableFunctionType::WriteRemote,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        })
        .await
        .unwrap();
    expected_starts.insert(
        cancelled_start_index,
        (
            HostFunctionName::P3HttpClientConsumeBodyChunk.to_string(),
            expected_cancelled_request,
        ),
    );

    let partial: HostResponse = HostResponseP3HttpClientConsumeBodyChunk {
        chunk: SerializableP3HttpBodyChunk::Cancelled,
    }
    .into();
    let expected_partial = partial.clone().into_typed_schema_value().unwrap();
    let partial_payload = oplog_service
        .upload_payload(&owned_agent_id, AgentMode::Durable, &partial)
        .await
        .unwrap();
    oplog
        .add(OplogEntry::cancelled(
            cancelled_start_index,
            Some(partial_payload),
            None,
            None,
        ))
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    let last_index = oplog_service
        .get_last_index(&owned_agent_id, AgentMode::Durable)
        .await
        .unwrap();
    let raw_entries = oplog_service
        .read_exact(
            TEST_READ,
            &owned_agent_id,
            AgentMode::Durable,
            OplogIndex::INITIAL,
            Into::<u64>::into(last_index),
        )
        .await
        .unwrap();

    let components: Arc<dyn ComponentService> = Arc::new(PanicComponentService);
    let check_egress = |actual: &TypedSchemaValue, expected: &SchemaValue| {
        assert_eq!(actual.value(), expected);
        assert!(!format!("{:?}", actual.graph()).contains("SecretSubstitution"));
    };

    let mut seen_starts = 0;
    let mut seen_ends = 0;
    let mut seen_cancelled = 0;
    for (index, raw_entry) in raw_entries {
        let public_entry = PublicOplogEntry::from_oplog_entry(
            index,
            raw_entry,
            oplog_service.clone(),
            components.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::new(1).unwrap(),
            ClaimVisibility::Hidden,
            None,
            None,
            &mut UnrestrictedOwnerStarts,
        )
        .await
        .unwrap_or_else(|err| panic!("rendering oplog entry {index} failed: {err}"));

        match &public_entry {
            PublicOplogEntry::Start(params) => {
                let (expected_name, expected_request) = expected_starts
                    .get(&index)
                    .unwrap_or_else(|| panic!("unexpected Start entry at {index}"));
                assert_eq!(&params.function_name, expected_name);
                assert_eq!(params.request.as_ref(), Some(expected_request));
                if let Some(expected) = expected_egress.get(&index) {
                    check_egress(params.request.as_ref().unwrap(), expected);
                    let divergence = with_expected_request(
                        Box::new(ReplayDivergence {
                            oplog_index: index,
                            expected: ReplayStep::HostCall(ReplayHostCall {
                                function_name: params.function_name.clone(),
                                durable_function_type: DurableFunctionType::WriteRemote.into(),
                                parent_start_index: None,
                                invocation_id: None,
                                observational_owner: None,
                                carries_request: true,
                                request: None,
                            }),
                            actual: ReplayStep::described("different call"),
                            mismatched: Vec::new(),
                            replay_start: None,
                        }),
                        &(oplog_service.clone() as Arc<dyn OplogService>),
                        &owned_agent_id,
                        AgentMode::Durable,
                    )
                    .await;
                    let ReplayStep::HostCall(call) = divergence.expected else {
                        panic!("expected host call")
                    };
                    check_egress(call.request.as_deref().unwrap(), expected);
                }
                seen_starts += 1;
            }
            PublicOplogEntry::End(params) => {
                let expected_response = expected_ends
                    .get(&index)
                    .unwrap_or_else(|| panic!("unexpected End entry at {index}"));
                assert_eq!(params.response.as_ref(), Some(expected_response));
                assert_eq!(params.start_index.next(), index);
                seen_ends += 1;
            }
            PublicOplogEntry::Cancelled(params) => {
                assert_eq!(params.start_index, cancelled_start_index);
                assert_eq!(params.partial.as_ref(), Some(&expected_partial));
                seen_cancelled += 1;
            }
            other => panic!("unexpected public oplog entry at {index}: {other:?}"),
        }

        // The same entries must survive the gRPC protobuf round-trip: this is
        // the transport boundary between the worker executor and the worker
        // service, i.e. the path `golem worker oplog` output travels through.
        let proto_entry: golem_api_grpc::proto::golem::worker::OplogEntry = public_entry
            .clone()
            .try_into()
            .unwrap_or_else(|err| panic!("protobuf conversion of entry {index} failed: {err}"));
        let encoded = proto_entry.encode_to_vec();
        let proto_entry =
            golem_api_grpc::proto::golem::worker::OplogEntry::decode(encoded.as_slice())
                .unwrap_or_else(|err| panic!("protobuf decoding of entry {index} failed: {err}"));
        let round_tripped: PublicOplogEntry = proto_entry
            .try_into()
            .unwrap_or_else(|err| panic!("public entry conversion at {index} failed: {err}"));
        assert_eq!(round_tripped, public_entry);

        // They must also survive the WIT conversion used by the in-component
        // oplog API (oplog processors / golem-api)
        let wit_entry: Result<crate::preview2::golem_api_1_x::oplog::PublicOplogEntry, String> =
            public_entry.try_into();
        let wit_entry = wit_entry
            .unwrap_or_else(|err| panic!("WIT conversion of oplog entry {index} failed: {err}"));
        if let Some(expected) = expected_egress.get(&index) {
            let crate::preview2::golem_api_1_x::oplog::PublicOplogEntry::Start(params) = wit_entry
            else {
                panic!("expected WIT Start entry")
            };
            let decoded =
                golem_schema::schema::wit::decode_typed(&params.request.unwrap()).unwrap();
            check_egress(&decoded, expected);
        }
    }

    assert_eq!(seen_starts, expected_starts.len());
    assert_eq!(seen_ends, expected_ends.len());
    assert_eq!(seen_cancelled, 1);
}

#[test]
fn mcp_discovery_metadata_roundtrips_public_oplog_without_recursive_type_values() {
    use golem_common::model::mcp_import::mcp_import_bridge_source;
    use golem_common::model::oplog::payload::types::{
        SerializableDiscoveredTools, SerializableMcpImportDiscovery,
        SerializableToolDiscoverySnapshot,
    };
    use golem_common::model::oplog::{HostResponseGolemToolTool, HostResponseGolemToolTools};
    use golem_common::schema::tool::DiscoveredTool;
    use golem_common::schema::{FromSchema, IntoSchema, SchemaValue};
    use golem_mcp_import::tool::{Limits, ProjectedTool};
    use serde_json::json;

    #[derive(FromSchema)]
    struct DiscoveryResponse {
        result: Result<SerializableToolDiscoverySnapshot, String>,
    }

    let mut tools = Vec::new();
    for depth in [0, 40] {
        let mut output = json!({"type":"string"});
        for _ in 0..depth {
            output = json!({"type":"object","properties":{"nested":output},"required":["nested"],"additionalProperties":false});
        }
        let tool = ProjectedTool::new(
            &json!({
                "name":"lookup",
                "description":"quoted \"text\" and \\ path — λ",
                "inputSchema":{
                    "type":"object", "properties":{"query":{"$ref":"#/$defs/Query"}},
                    "required":["query"], "additionalProperties":false,
                    "$defs":{"Query":{"type":"string"}}
                },
                "outputSchema":output
            }),
            "lookup",
            Limits::default(),
        )
        .unwrap();
        tools.push(DiscoveredTool::new(
            tool.definition,
            mcp_import_bridge_source(),
        ));
    }
    let serialized_tools = SerializableDiscoveredTools(tools);
    assert!(matches!(
        serialized_tools.to_value(),
        SchemaValue::String(_)
    ));
    assert_eq!(
        SerializableDiscoveredTools::from_value(&serialized_tools.to_value()).unwrap(),
        serialized_tools,
    );
    assert!(
        SerializableDiscoveredTools::from_value(&SchemaValue::String("[] trailing".into()))
            .is_err()
    );
    assert!(SerializableDiscoveredTools::from_value(&SchemaValue::String("{".into())).is_err());
    assert!(
        SerializableDiscoveredTools::from_value(&SchemaValue::List {
            elements: Vec::new()
        })
        .is_err()
    );
    let snapshot = SerializableToolDiscoverySnapshot {
        deployment_revision: Some(37),
        dynamic_tools: vec![
            SerializableMcpImportDiscovery {
                import_index: 0,
                tools: serialized_tools.clone(),
                exclusions: Vec::new(),
            },
            SerializableMcpImportDiscovery {
                import_index: 1,
                tools: SerializableDiscoveredTools::default(),
                exclusions: vec![("excluded".into(), "unrepresentable schema".into())],
            },
            SerializableMcpImportDiscovery {
                import_index: 2,
                tools: serialized_tools,
                exclusions: Vec::new(),
            },
        ],
    };
    for result in [
        Ok(snapshot),
        Ok(SerializableToolDiscoverySnapshot {
            deployment_revision: None,
            dynamic_tools: Vec::new(),
        }),
        Err("registry unavailable".into()),
    ] {
        for response in [
            HostResponse::from(HostResponseGolemToolTools {
                result: result.clone(),
            }),
            HostResponse::from(HostResponseGolemToolTool {
                result: result.clone(),
            }),
        ] {
            let public_entry = PublicOplogEntry::End(EndParams {
                timestamp: Timestamp::now_utc(),
                start_index: OplogIndex::INITIAL,
                response: Some(host_response_to_public_value(response, None).unwrap()),
                forced_commit: false,
                span_finished: None,
                span_attributes: None,
            });
            let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
                public_entry.clone().try_into().unwrap();
            let decoded = golem_api_grpc::proto::golem::worker::OplogEntry::decode(
                proto.encode_to_vec().as_slice(),
            )
            .unwrap();
            let roundtripped: PublicOplogEntry = decoded.try_into().unwrap();
            assert_eq!(roundtripped, public_entry);
            let PublicOplogEntry::End(end) = roundtripped else {
                panic!("expected End");
            };
            let restored = DiscoveryResponse::from_value(end.response.unwrap().value()).unwrap();
            assert_eq!(restored.result, result);
            let _: crate::preview2::golem_api_1_x::oplog::PublicOplogEntry =
                public_entry.try_into().unwrap();
        }
    }
}

#[test]
fn invocation_handle_public_result_retains_tool_values_and_errors() {
    use golem_common::model::oplog::payload::HostResponseGolemRpcInvocationAwait;
    use golem_common::model::oplog::payload::types::{
        PublicInvocationAwait, RecordedInvocationOutput, SerializableInvocationOutput,
    };
    use golem_common::model::oplog::types::{
        SerializableCustomToolError, SerializableRpcError, SerializableToolError,
        SerializableToolInvocationResult,
    };
    use golem_common::schema::FromSchema;

    for result in [
        Ok(SerializableInvocationOutput::Tool(
            SerializableToolInvocationResult {
                result: Some(Box::new(
                    ("found".to_string(), 83_u32)
                        .into_typed_schema_value()
                        .unwrap(),
                )),
            },
        )),
        Err(SerializableRpcError::RemoteToolError {
            error: Box::new(SerializableToolError::CustomError(Box::new(
                SerializableCustomToolError {
                    name: "missing-record".into(),
                    payload: (41_u64, "reason".to_string())
                        .into_typed_schema_value()
                        .unwrap(),
                },
            ))),
        }),
    ] {
        let expected = PublicInvocationAwait { result };
        let (recorded, schema) = match expected.result.clone() {
            Ok(SerializableInvocationOutput::Agent(value)) => {
                (Ok(RecordedInvocationOutput::Agent(value)), None)
            }
            Ok(SerializableInvocationOutput::Tool(output)) => {
                let (schema, value) = output.result.map(|value| value.into_parts()).unzip();
                (Ok(RecordedInvocationOutput::Tool(value)), schema)
            }
            Err(error) => (Err(error), None),
        };
        let response = HostResponseGolemRpcInvocationAwait { result: recorded };
        let public = host_response_to_public_value(response.into(), schema).unwrap();
        let restored = PublicInvocationAwait::from_value(public.value()).unwrap();
        assert_eq!(restored, expected);
        let entry = PublicOplogEntry::End(EndParams {
            timestamp: Timestamp::now_utc(),
            start_index: OplogIndex::from_u64(3),
            response: Some(public),
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
        });
        let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            entry.clone().try_into().unwrap();
        let decoded = golem_api_grpc::proto::golem::worker::OplogEntry::decode(
            proto.encode_to_vec().as_slice(),
        )
        .unwrap();
        assert_eq!(PublicOplogEntry::try_from(decoded).unwrap(), entry);
        let _: crate::preview2::golem_api_1_x::oplog::PublicOplogEntry = entry.try_into().unwrap();
    }
}

#[test]
fn secret_verify_mac_public_result_shows_the_key_revision_and_verdict() {
    use golem_common::model::agent_secret::AgentSecretRevision;
    use golem_common::model::oplog::payload::HostResponseSecretMacVerified;
    use golem_common::model::oplog::payload::types::{
        PublicSecretMacVerdict, PublicSecretMacVerified, SecretEgressError, SecretMacVerdict,
        SecretVerifyMacError,
    };
    use golem_common::schema::FromSchema;

    let project = |result| {
        let public =
            host_response_to_public_value(HostResponseSecretMacVerified { result }.into(), None)
                .unwrap();
        PublicSecretMacVerified::from_value(public.value())
            .unwrap()
            .result
    };
    for valid in [true, false] {
        assert_eq!(
            project(Ok(SecretMacVerdict {
                path: vec!["service".into(), "token".into()],
                revision: AgentSecretRevision::new(5).unwrap(),
                valid,
            })),
            Ok(PublicSecretMacVerdict {
                key: "‹secret service.token r5›".into(),
                valid,
            })
        );
    }
    for error in [
        SecretVerifyMacError::Refused(SecretEgressError::HoldDenied),
        SecretVerifyMacError::UnsupportedKey,
    ] {
        assert_eq!(project(Err(error)), Err(error));
    }
}

#[test]
async fn secret_disguise_public_result_redacts_the_stand_in() {
    use golem_common::base_model::oplog::secret::{SecretStandInIdentity, SecretStandInMapping};
    use golem_common::model::oplog::payload::HostResponseSecretDisguised;
    use golem_common::model::oplog::payload::types::PublicSecretDisguised;
    use golem_common::schema::FromSchema;
    use golem_common::schema::schema_value::SecretOwner;

    let stand_in = format!("golem_secret_{}", "0123456789abcdef".repeat(4));
    let mapping = SecretStandInMapping {
        holder_environment_id: Uuid::from_u128(17).into(),
        holder: AgentId::from_parts(3, 7),
        identity: SecretStandInIdentity {
            environment_id: Uuid::from_u128(19).into(),
            owner: SecretOwner::Environment,
            secret_id: Uuid::from_u128(23),
        },
        path: vec!["service".into(), "token".into()],
        stand_in: stand_in.clone(),
    };
    let response = HostResponseSecretDisguised {
        result: Ok((&mapping).into()),
    };
    let public = PublicOplogEntry::End(EndParams {
        timestamp: Timestamp::now_utc(),
        start_index: OplogIndex::from_u64(3),
        response: Some(host_response_to_public_value(response.into(), None).unwrap()),
        forced_commit: false,
        span_finished: None,
        span_attributes: None,
    });
    let json = serde_json::to_string(&public).unwrap();
    assert!(!json.contains(&stand_in));
    assert!(json.contains("‹secret service.token›"));
    assert!(public.matches(&CompiledQuery::parse("service").unwrap()));
    assert!(!public.matches(&CompiledQuery::parse(&stand_in).unwrap()));
    let PublicOplogEntry::End(end) = public else {
        unreachable!()
    };
    let projected = PublicSecretDisguised::from_value(end.response.unwrap().value()).unwrap();
    assert_eq!(projected.result.unwrap(), "‹secret service.token›");

    let raw = OplogEntry::SecretStandInCreated {
        timestamp: Timestamp::now_utc().rounded(),
        mapping: Box::new(mapping),
    };
    let encoded = golem_common::serialization::serialize(&raw).unwrap();
    assert_eq!(
        golem_common::serialization::decode::<OplogEntry>(&encoded).unwrap(),
        raw
    );
    let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
        raw.clone().try_into().unwrap();
    assert_eq!(OplogEntry::try_from(proto).unwrap(), raw);
    let wit: crate::preview2::golem_api_1_x::oplog::OplogEntry = raw.clone().try_into().unwrap();
    assert_eq!(
        golem_common::model::oplog::OplogEnrichmentEntry::try_from(wit).unwrap(),
        raw.clone().into()
    );
    let (oplog_service, owned_agent_id, _oplog) = open_test_oplog("secret-stand-in").await;
    let public = PublicOplogEntry::from_oplog_entry(
        OplogIndex::INITIAL,
        raw,
        oplog_service,
        Arc::new(PanicComponentService),
        &owned_agent_id,
        AgentMode::Durable,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        ComponentRevision::INITIAL,
        ClaimVisibility::Hidden,
        None,
        None,
        &mut UnrestrictedOwnerStarts,
    )
    .await
    .unwrap();
    let json = serde_json::to_string(&public).unwrap();
    assert!(!json.contains(&stand_in));
    assert!(json.contains("‹secret service.token›"));
    assert!(public.matches(&CompiledQuery::parse("service").unwrap()));
    assert!(!public.matches(&CompiledQuery::parse(&stand_in).unwrap()));
    let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
        public.clone().try_into().unwrap();
    assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), public);
    let wit: crate::preview2::golem_api_1_x::oplog::PublicOplogEntry = public.try_into().unwrap();
    let crate::preview2::golem_api_1_x::oplog::PublicOplogEntry::SecretStandInCreated(hint) = wit
    else {
        panic!("expected secret stand-in hint");
    };
    assert_eq!(hint.secret, "‹secret service.token›");
}

async fn open_test_oplog(
    name: &str,
) -> (
    Arc<PrimaryOplogService>,
    OwnedAgentId,
    Arc<dyn crate::services::oplog::Oplog>,
) {
    let oplog_service = Arc::new(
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
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = crate::test_agent_id(name);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    (oplog_service, owned_agent_id, oplog)
}

async fn add_tool_contract(oplog: &Arc<dyn Oplog>, result: Option<SchemaGraph>) -> OplogIndex {
    let contract = golem_common::model::oplog::ToolResultContract { result };
    oplog
        .add(OplogEntry::ToolResultContract {
            timestamp: Timestamp::now_utc(),
            digest: contract.digest().unwrap(),
            contract: oplog.upload_payload(&contract).await.unwrap(),
        })
        .await
        .unwrap()
}

#[test]
async fn a_tool_success_shows_the_schema_of_the_contract_its_end_names() {
    let (service, owner, oplog) = open_test_oplog("tool-result-contract").await;
    let field = |name: &str| NamedFieldType {
        name: name.into(),
        body: SchemaType::string(),
        metadata: Default::default(),
    };
    let route = SchemaGraph::anonymous(SchemaType::record(vec![
        field("source"),
        field("destination"),
    ]));
    let swapped = SchemaGraph::anonymous(SchemaType::record(vec![
        field("destination"),
        field("source"),
    ]));
    let named = add_tool_contract(&oplog, Some(route.clone())).await;
    add_tool_contract(&oplog, Some(swapped.clone())).await;
    let mislabelled = {
        let contract = golem_common::model::oplog::ToolResultContract {
            result: Some(swapped),
        };
        oplog
            .add(OplogEntry::ToolResultContract {
                timestamp: Timestamp::now_utc(),
                digest: [7; 32],
                contract: oplog.upload_payload(&contract).await.unwrap(),
            })
            .await
            .unwrap()
    };
    let start = oplog
        .add(OplogEntry::Suspend {
            timestamp: Timestamp::now_utc(),
        })
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    let terminal = start.next();
    let value = SchemaValue::Record {
        fields: vec![
            SchemaValue::String("Oslo".into()),
            SchemaValue::String("Bergen".into()),
        ],
    };
    let response: HostResponse = HostResponseEntityInvocation {
        terminal: SerializableToolOperationTerminal {
            body_execution: SerializableEntityBodyExecution::Executed,
            result: RecordedToolResult::Success(Some(value.clone())),
            admission_refusal: None,
        },
    }
    .into();
    let public = async |tool_contract| {
        PublicOplogEntry::from_oplog_entry(
            terminal,
            OplogEntry::end(
                start,
                Some(oplog.upload_payload(&response).await.unwrap()),
                false,
                None,
                None,
                tool_contract,
            ),
            service.clone(),
            Arc::new(PanicComponentService),
            &owner,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            ClaimVisibility::Hidden,
            None,
            None,
            &mut UnrestrictedOwnerStarts,
        )
        .await
    };

    let PublicOplogEntry::End(end) = public(Some(named)).await.unwrap() else {
        panic!("expected End")
    };
    assert_eq!(
        end.response.unwrap(),
        golem_common::model::oplog::types::PublicToolOperationTerminal {
            body_execution: SerializableEntityBodyExecution::Executed,
            result: Ok(SerializableToolStructuredResult {
                result: Some(
                    golem_common::model::oplog::payload::types::SerializableToolResultValue::from_typed(
                        &TypedSchemaValue::new(route, value),
                    )
                    .unwrap()
                ),
            }),
            admission_refusal: None,
        }
        .into_typed_schema_value()
        .unwrap()
    );

    for (tool_contract, reason) in [
        (None, "names no contract"),
        (Some(mislabelled), "does not match its digest"),
        (Some(start), "is not ToolResultContract"),
        (Some(terminal), "does not precede its user"),
    ] {
        let Err(super::conversion::PublicEntryError::Unreadable(unreadable)) =
            public(tool_contract).await
        else {
            panic!("{reason}: expected an unreadable entry");
        };
        let crate::services::oplog::OplogReadError::Corruption { detail, .. } = &unreadable.error
        else {
            panic!("{reason}: expected corrupt history, got {unreadable:?}");
        };
        assert!(detail.contains(reason), "{detail}");
        assert!(!detail.contains("Oslo"), "{detail}");
    }
}

/// The session of an external tool records a success without its schema. The public oplog shows the
/// typed output, and a stream keeps its handle.
#[test]
async fn the_session_result_of_an_external_tool_is_shown_typed() {
    use golem_common::model::durable_stream::{
        DURABLE_STREAM_FORMAT_VERSION, LocalStreamId, SessionStreamRole, StreamBindingRecord,
        StreamRecordReference, StreamRegistrationInvocation, StreamSessionRecord,
        StreamSessionRemoteResultRecord,
    };
    use golem_common::model::tool::{
        RecordedToolInvocationOutput, SerializableToolInvocationResult, ToolInvocationOutput,
    };
    use golem_common::schema::stream::SchemaValueStream;
    use golem_common::schema::{IntoSchema, streaming::encode_recursive_stream_value};

    let (service, owner, oplog) = open_test_oplog("external-tool-session").await;
    let schema = SchemaGraph::anonymous(SchemaType::u64());
    let output = ToolInvocationOutput {
        outcome: Ok(SerializableToolInvocationResult {
            result: Some(Box::new(TypedSchemaValue::new(
                schema.clone(),
                SchemaValue::U64(917),
            ))),
        }),
        stdout: None,
        stderr: Some(SchemaValueStream::from_host_endpoint(())),
    };
    let encode = |value: SchemaValue| {
        encode_recursive_stream_value(&value, |_, _| Ok(0))
            .unwrap()
            .encode_to_vec()
    };
    let record = |result: Vec<u8>| {
        StreamSessionRecord::RemoteResult(StreamSessionRemoteResultRecord {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            session_key: StreamRegistrationInvocation::Local(Uuid::from_u128(0x917).into()),
            result,
            stream_mappings: vec![StreamBindingRecord {
                transport_stream_id: 47,
                source: StreamRecordReference::Local(LocalStreamId(OplogIndex::INITIAL)),
                role: SessionStreamRole::ToolStderr,
            }],
        })
    };
    let typed = encode(output.to_value());
    let (recorded, declared) = RecordedToolInvocationOutput::from_output(output);
    let recorded = encode(recorded.to_value());
    assert_ne!(recorded, typed);
    assert_eq!(declared, Some(schema.clone()));

    let contract = add_tool_contract(&oplog, Some(schema)).await;
    oplog.commit(CommitLevel::Always).await.unwrap();
    let entry = PublicOplogEntry::from_oplog_entry(
        contract.next(),
        OplogEntry::StreamSession {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            record: oplog.upload_payload(&record(recorded)).await.unwrap(),
            summary: None,
            tool_contract: Some(contract),
        },
        service,
        Arc::new(PanicComponentService),
        &owner,
        AgentMode::Durable,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        ComponentRevision::INITIAL,
        ClaimVisibility::Hidden,
        None,
        None,
        &mut UnrestrictedOwnerStarts,
    )
    .await
    .unwrap();
    let PublicOplogEntry::StreamSession(session) = entry else {
        panic!("expected StreamSession")
    };
    assert_eq!(
        session.record,
        record(typed).into_typed_schema_value().unwrap()
    );
}

#[test]
async fn referring_host_responses_resolve_the_journal_and_keep_the_public_shape() {
    use golem_common::model::durable_stream::{
        DURABLE_STREAM_FORMAT_VERSION, LocalStreamId, SessionStreamRole, StreamBindingRecord,
        StreamRecordReference, StreamRegistrationInvocation, StreamSessionRecord,
        StreamSessionRemoteResultRecord,
    };
    use golem_common::model::oplog::HostResponseGolemRpcInvokeAndAwait;
    use golem_common::model::oplog::payload::types::{RecordedRpcResult, RemoteResultReference};
    use golem_common::schema::FromSchema;

    #[derive(golem_common::schema::FromSchema)]
    struct RpcResponse {
        result: Result<SchemaValue, golem_common::model::oplog::types::SerializableRpcError>,
    }
    #[derive(golem_common::schema::FromSchema)]
    struct ToolTerminal {
        body_execution: SerializableEntityBodyExecution,
        result: Result<SerializableToolStructuredResult, SerializableToolRpcError>,
        admission_refusal:
            Option<golem_common::model::oplog::types::SerializableToolAdmissionRefusal>,
    }

    for entity in [false, true] {
        let (service, owner, oplog) = open_test_oplog("one-caller-result").await;
        let start = oplog
            .add(OplogEntry::Start {
                timestamp: Timestamp::now_utc(),
                parent_start_index: None,
                function_name: if entity {
                    HostFunctionName::GolemEntityInvoke
                } else {
                    HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult
                },
                invocation_id: None,
                observational_owner: None,
                request: None,
                durable_function_type: DurableFunctionType::WriteRemote,
                span_started: None,
                denial: None,
                creation_record: None,
                tool_contract: None,
            })
            .await
            .unwrap();
        let key = StreamRegistrationInvocation::Local(Uuid::from_u128(117).into());
        let expected = SchemaValue::Record {
            fields: vec![
                SchemaValue::String("the only result bytes".into()),
                SchemaValue::Tuple { elements: vec![] },
                SchemaValue::Tuple { elements: vec![] },
            ],
        };
        let actual = SchemaValue::Record {
            fields: vec![
                SchemaValue::String("the only result bytes".into()),
                SchemaValue::Tuple { elements: vec![] },
                SchemaValue::Stream(
                    golem_common::schema::stream::SchemaValueStream::from_host_endpoint(()),
                ),
            ],
        };
        let record = StreamSessionRecord::RemoteResult(StreamSessionRemoteResultRecord {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            session_key: key.clone(),
            result: golem_common::schema::streaming::encode_recursive_stream_value(
                &actual,
                |_, _| Ok(0),
            )
            .unwrap()
            .encode_to_vec(),
            stream_mappings: vec![StreamBindingRecord {
                transport_stream_id: 91,
                source: StreamRecordReference::Local(LocalStreamId(OplogIndex::from_u64(7))),
                role: SessionStreamRole::Output,
            }],
        });
        let journal = oplog
            .add(OplogEntry::StreamSession {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: entity.then_some(start),
                record: oplog.upload_payload(&record).await.unwrap(),
                summary: None,
                tool_contract: None,
            })
            .await
            .unwrap();
        // 55296 is a surrogate, not a char; the decoder names it in its error text.
        let malformed_journal = oplog
            .add(OplogEntry::StreamSession {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: entity.then_some(start),
                record: oplog
                    .upload_payload(&StreamSessionRecord::RemoteResult(
                        StreamSessionRemoteResultRecord {
                            format_version: DURABLE_STREAM_FORMAT_VERSION,
                            session_key: key.clone(),
                            result: golem_schema::proto::golem::schema::SchemaValue {
                                value: Some(
                                    golem_schema::proto::golem::schema::schema_value::Value::CharValue(
                                        55_296,
                                    ),
                                ),
                            }
                            .encode_to_vec(),
                            stream_mappings: vec![],
                        },
                    ))
                    .await
                    .unwrap(),
                summary: None,
                tool_contract: None,
            })
            .await
            .unwrap();
        let reference = RemoteResultReference {
            index: journal,
            session_key: key,
        };
        let graph = SchemaGraph::anonymous(SchemaType::record(vec![
            NamedFieldType {
                name: "text".into(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
            NamedFieldType {
                name: "unit".into(),
                body: SchemaType::tuple(vec![]),
                metadata: Default::default(),
            },
            NamedFieldType {
                name: "output".into(),
                body: SchemaType::stream(Some(SchemaType::u32())),
                metadata: Default::default(),
            },
        ]));
        let contract = add_tool_contract(&oplog, Some(graph)).await;
        for case in ["valid", "another session", "malformed"] {
            let invalid = case != "valid";
            let mut reference = reference.clone();
            match case {
                "another session" => {
                    reference.session_key =
                        StreamRegistrationInvocation::Local(Uuid::from_u128(118).into())
                }
                "malformed" => reference.index = malformed_journal,
                _ => {}
            }
            let response: HostResponse = if entity {
                HostResponseEntityInvocation {
                    terminal: SerializableToolOperationTerminal {
                        body_execution: SerializableEntityBodyExecution::Executed,
                        result: RecordedToolResult::RemoteSuccess(reference),
                        admission_refusal: None,
                    },
                }
                .into()
            } else {
                HostResponseGolemRpcInvokeAndAwait {
                    result: RecordedRpcResult::Remote(reference),
                }
                .into()
            };
            // RPC projection reads the Start's attribution. No request payload is needed to resolve the value.
            let entry = OplogEntry::End {
                timestamp: Timestamp::now_utc(),
                start_index: start,
                response: Some(oplog.upload_payload(&response).await.unwrap()),
                forced_commit: false,
                span_finished: None,
                span_attributes: None,
                tool_contract: entity.then_some(contract),
            };
            oplog.commit(CommitLevel::Always).await.unwrap();
            let terminal = contract.next();
            let public = PublicOplogEntry::from_oplog_entry(
                terminal,
                entry,
                service.clone(),
                Arc::new(PanicComponentService),
                &owner,
                AgentMode::Durable,
                test_component_id(),
                OwnerKind::ComponentAgent,
                None,
                ComponentRevision::INITIAL,
                ClaimVisibility::Hidden,
                None,
                None,
                &mut UnrestrictedOwnerStarts,
            )
            .await;
            if invalid {
                // An invalid or malformed reference is corrupt history of the owner at the
                // terminal, not text that a guest call records, and shows no stored value.
                let Err(super::conversion::PublicEntryError::Unreadable(unreadable)) = public
                else {
                    panic!("{case}: expected an unreadable entry, got {public:?}");
                };
                assert_eq!(unreadable.agent_id, owner.agent_id, "{case}");
                let crate::services::oplog::OplogReadError::Corruption { detail, .. } =
                    &unreadable.error
                else {
                    panic!("{case}: expected corrupt history, got {unreadable:?}");
                };
                assert!(
                    detail.starts_with(&format!(
                        "invalid remote result at oplog index {terminal}: "
                    )),
                    "{case}: {detail}"
                );
                assert!(
                    !unreadable.to_string().contains("55296"),
                    "{case}: {unreadable}"
                );
                continue;
            }
            let PublicOplogEntry::End(end) = public.unwrap() else {
                panic!("expected End")
            };
            let value = end.response.as_ref().unwrap();
            if entity {
                let terminal = ToolTerminal::from_value(value.value()).unwrap();
                assert_eq!(
                    terminal.body_execution,
                    SerializableEntityBodyExecution::Executed
                );
                assert_eq!(terminal.admission_refusal, None);
                assert_eq!(
                    terminal
                        .result
                        .unwrap()
                        .result
                        .unwrap()
                        .into_typed()
                        .unwrap()
                        .value(),
                    &expected
                );
            } else {
                assert_eq!(
                    RpcResponse::from_value(value.value())
                        .unwrap()
                        .result
                        .unwrap(),
                    expected
                );
            }
            let public = PublicOplogEntry::End(end);
            let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
                public.clone().try_into().unwrap();
            assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), public);
            let _: crate::preview2::golem_api_1_x::oplog::PublicOplogEntry =
                public.try_into().unwrap();
        }
    }
}

#[test]
async fn remote_public_projection_matches_inline_for_nested_rpc_and_custom_errors() {
    use golem_common::model::durable_stream::{
        DURABLE_STREAM_FORMAT_VERSION, LocalStreamId, SessionStreamRole, StreamBindingRecord,
        StreamRecordReference, StreamRegistrationInvocation, StreamSessionRecord,
        StreamSessionRemoteResultRecord,
    };
    use golem_common::model::oplog::HostResponseGolemRpcInvokeAndAwait;
    use golem_common::model::oplog::payload::types::{
        RecordedRpcResult, RemoteResultReference, SerializableCustomToolError,
        SerializableToolError,
    };
    for tool in [false, true] {
        for custom_error in [None, Some("partial-output".to_string())] {
            let (service, owner, oplog) = open_test_oplog("adversarial-remote-public").await;
            let parent = Some(OplogIndex::from_u64(1));
            let start = oplog
                .add(OplogEntry::Start {
                    timestamp: Timestamp::now_utc(),
                    parent_start_index: parent,
                    function_name: if tool {
                        HostFunctionName::GolemEntityInvoke
                    } else {
                        HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult
                    },
                    invocation_id: None,
                    observational_owner: None,
                    request: None,
                    durable_function_type: DurableFunctionType::WriteRemote,
                    span_started: None,
                    denial: None,
                    creation_record: None,
                    tool_contract: None,
                })
                .await
                .unwrap();
            let key = StreamRegistrationInvocation::Local(Uuid::new_v4().into());
            let value = SchemaValue::Tuple {
                elements: vec![
                    SchemaValue::String("non-ASCII payload: λ\n\0".into()),
                    SchemaValue::Stream(
                        golem_common::schema::stream::SchemaValueStream::from_host_endpoint(()),
                    ),
                ],
            };
            let graph = SchemaGraph::anonymous(SchemaType::tuple(vec![
                SchemaType::string(),
                SchemaType::stream(Some(SchemaType::u32())),
            ]));
            let stripped = crate::durable_host::durable_session::strip_streams(value.clone());
            let journal = oplog
                .add(OplogEntry::StreamSession {
                    timestamp: Timestamp::now_utc(),
                    entity_parent_start_index: if tool { Some(start) } else { parent },
                    record: oplog
                        .upload_payload(&StreamSessionRecord::RemoteResult(
                            StreamSessionRemoteResultRecord {
                                format_version: DURABLE_STREAM_FORMAT_VERSION,
                                session_key: key.clone(),
                                result:
                                    golem_common::schema::streaming::encode_recursive_stream_value(
                                        &value,
                                        |_, _| Ok(0),
                                    )
                                    .unwrap()
                                    .encode_to_vec(),
                                stream_mappings: vec![StreamBindingRecord {
                                    transport_stream_id: 91,
                                    source: StreamRecordReference::Local(LocalStreamId(start)),
                                    role: SessionStreamRole::Output,
                                }],
                            },
                        ))
                        .await
                        .unwrap(),
                    summary: None,
                    tool_contract: None,
                })
                .await
                .unwrap();
            let reference = RemoteResultReference {
                index: journal,
                session_key: key,
            };
            let inline_result = match &custom_error {
                Some(name) => Err(SerializableToolRpcError::RemoteToolError(Box::new(
                    SerializableToolError::CustomError(Box::new(SerializableCustomToolError {
                        name: name.clone(), payload: TypedSchemaValue::new(graph.clone(), stripped.clone()),
                    }))
                ))),
                None => Ok(SerializableToolStructuredResult {
                    result: Some(golem_common::model::oplog::payload::types::SerializableToolResultValue::from_typed(
                        &TypedSchemaValue::new(graph.clone(), stripped.clone()),
                    ).unwrap()),
                }),
            };
            let expected = if tool {
                golem_common::model::oplog::types::PublicToolOperationTerminal {
                    body_execution: SerializableEntityBodyExecution::Executed,
                    result: inline_result,
                    admission_refusal: None,
                }
                .into_typed_schema_value()
                .unwrap()
            } else {
                super::conversion::host_response_to_public_value(
                    HostResponseGolemRpcInvokeAndAwait {
                        result: RecordedRpcResult::Inline(Ok(stripped)),
                    }
                    .into(),
                    None,
                )
                .unwrap()
            };
            let contract = add_tool_contract(&oplog, Some(graph.clone())).await;
            let tool_contract = (tool && custom_error.is_none()).then_some(contract);
            let remote: HostResponse = if tool {
                HostResponseEntityInvocation {
                    terminal: SerializableToolOperationTerminal {
                        body_execution: SerializableEntityBodyExecution::Executed,
                        result: match custom_error {
                            Some(name) => RecordedToolResult::RemoteCustomError {
                                reference,
                                name,
                                graph: Box::new(graph),
                            },
                            None => RecordedToolResult::RemoteSuccess(reference),
                        },
                        admission_refusal: None,
                    },
                }
                .into()
            } else {
                HostResponseGolemRpcInvokeAndAwait {
                    result: RecordedRpcResult::Remote(reference),
                }
                .into()
            };
            let response = oplog.upload_payload(&remote).await.unwrap();
            oplog.commit(CommitLevel::Always).await.unwrap();
            let public = PublicOplogEntry::from_oplog_entry(
                contract.next(),
                OplogEntry::end(start, Some(response), false, None, None, tool_contract),
                service,
                Arc::new(PanicComponentService),
                &owner,
                AgentMode::Durable,
                test_component_id(),
                OwnerKind::ComponentAgent,
                None,
                ComponentRevision::INITIAL,
                ClaimVisibility::Hidden,
                None,
                None,
                &mut UnrestrictedOwnerStarts,
            )
            .await
            .unwrap();
            let PublicOplogEntry::End(end) = public else {
                panic!("expected End")
            };
            assert_eq!(end.response.unwrap(), expected);
        }
    }
}

#[test]
async fn pending_and_started_methods_expose_original_input_without_component_metadata() {
    use golem_common::model::agent::{AgentMethodInput, JsonMethodInput, PublicMethodInput};
    use golem_common::model::caller::Caller;
    use golem_common::model::card::{InvocationWalletPin, WalletVersionToken};
    use golem_common::model::invocation_context::InvocationContextStack;
    use golem_common::model::{AgentInvocationPayload, InvocationId};
    use golem_common::schema::FromSchema;

    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("original-input").await;
    let key = InvocationId(Uuid::new_v4());
    let context = InvocationContextStack::fresh();
    let input = JsonMethodInput::capture(br#"{"rejected":1e400,"signedZero":-0.0}"#).unwrap();
    let (operation, payload) = AgentInvocationPayload::AgentMethod {
        method_name: "removed_method".into(),
        allow_streams: false,
        input: AgentMethodInput::PublicJson(input.clone()),
        caller: Caller::anonymous(),
        parent_invocation: None,
        scope_card: None,
    }
    .into_stored();
    let payload = oplog.upload_payload(&payload).await.unwrap();
    let pending = OplogEntry::pending_agent_invocation(
        None,
        key,
        Box::new(operation.clone()),
        payload.clone(),
        context.trace_id.clone(),
        context.trace_states.clone(),
        context.to_oplog_data(),
        Default::default(),
        true,
        None,
    );
    let started = OplogEntry::AgentInvocationStarted {
        ancestors: Default::default(),
        timestamp: Timestamp::now_utc(),
        invocation_id: key,
        operation: Box::new(operation),
        payload,
        trace_id: context.trace_id.clone(),
        trace_states: context.trace_states.clone(),
        invocation_context: context.to_oplog_data(),
        wallet_pin: Box::new(InvocationWalletPin {
            wallet_token: WalletVersionToken {
                wallet_id_hash: [0; 32],
                generation: 0,
            },
            pinned_card_ids: Vec::new(),
            scope_card_id: None,
        }),
    };
    for entry in [pending, started] {
        let public = PublicOplogEntry::from_oplog_entry(
            OplogIndex::INITIAL,
            entry,
            oplog_service.clone(),
            Arc::new(PanicComponentService),
            &owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            ClaimVisibility::Hidden,
            None,
            None,
            &mut UnrestrictedOwnerStarts,
        )
        .await
        .unwrap();
        let invocation = match public {
            PublicOplogEntry::PendingAgentInvocation(params) => params.invocation,
            PublicOplogEntry::AgentInvocationStarted(params) => params.invocation,
            _ => panic!("expected a method invocation"),
        };
        let PublicAgentInvocation::AgentMethodInvocation(method) = invocation else {
            panic!("expected original method input")
        };
        let PublicMethodInput::PublicJson(raw) =
            PublicMethodInput::from_value(method.function_input.value()).unwrap()
        else {
            panic!("expected captured JSON")
        };
        assert_eq!(raw, input.as_str());
    }
}

fn log_entry(message_size: usize) -> OplogEntry {
    OplogEntry::Log {
        timestamp: Timestamp::now_utc(),
        invocation: None,
        parent_start_index: None,
        level: LogLevel::Stdout,
        context: "context".to_string(),
        message: "x".repeat(message_size),
        trace_context: None,
    }
}

fn page_limits(max_bytes: usize, max_entry_bytes: usize) -> PublicOplogPageLimits {
    PublicOplogPageLimits {
        count: 10,
        max_bytes,
        max_entry_bytes,
    }
}

fn public_page_entries(
    entries: &[golem_api_grpc::proto::golem::worker::OplogPageEntry],
) -> Vec<PublicOplogPageEntry> {
    entries
        .iter()
        .map(|entry| PublicOplogPageEntry::try_from(entry.clone()).unwrap())
        .collect()
}

fn page_indices(
    entries: &[golem_api_grpc::proto::golem::worker::OplogPageEntry],
) -> Vec<(OplogIndex, bool)> {
    public_page_entries(entries)
        .iter()
        .map(|entry| match entry {
            PublicOplogPageEntry::Included(entry) => (entry.oplog_index, true),
            PublicOplogPageEntry::Omitted(omitted) => (omitted.oplog_index, false),
        })
        .collect()
}

#[test]
async fn oplog_pages_omit_entries_larger_than_the_entry_limit() {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("omit-large-entries").await;
    let small_index = oplog.add(log_entry(10)).await.unwrap();
    let large_payload = vec![0xAB; 5000];
    let snapshot_index = oplog
        .add(OplogEntry::Snapshot {
            timestamp: Timestamp::now_utc(),
            data: oplog.upload_payload(&large_payload).await.unwrap(),
            mime_type: "application/octet-stream".to_string(),
            active_cards: Vec::new(),
            wallet_generation: 0,
            filesystem_snapshot: None,
            bootstrap: Some(OplogRegion {
                start: OplogIndex::from_u64(3),
                end: OplogIndex::from_u64(7),
            }),
        })
        .await
        .unwrap();
    let large_log_index = oplog.add(log_entry(5000)).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    let page_revision = ComponentRevision::new(5).unwrap();

    let page = get_public_oplog_page(
        Arc::new(PanicComponentService),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        page_revision,
        OplogIndex::INITIAL,
        page_limits(1_000_000, 1000),
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();
    assert_eq!(
        page_indices(&page.entries),
        vec![
            (small_index, true),
            (snapshot_index, false),
            (large_log_index, false)
        ]
    );

    for (page_entry, entry_type) in public_page_entries(&page.entries)[1..]
        .iter()
        .zip(["Snapshot", "Log"])
    {
        let PublicOplogPageEntry::Omitted(omitted) = page_entry else {
            unreachable!()
        };
        let full = get_public_oplog_entry(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            omitted.oplog_index,
            Some(omitted.component_revision),
            ClaimVisibility::Hidden,
        )
        .await
        .unwrap();
        let full_size = prost::Message::encoded_len(
            &golem_api_grpc::proto::golem::worker::OplogEntryWithIndex::try_from(full.clone())
                .unwrap(),
        );
        assert_eq!(omitted.entry_type, entry_type);
        assert_eq!(full.entry.entry_type(), entry_type);
        assert_eq!(omitted.timestamp, full.entry.timestamp());
        assert_eq!(omitted.attribution, full.attribution);
        assert_eq!(omitted.size, full_size as u64);
        assert_eq!(omitted.component_revision, page_revision);
        assert!(omitted.size > 5000);
    }

    let PublicOplogEntry::Snapshot(snapshot) = get_public_oplog_entry(
        Arc::new(PanicComponentService),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        snapshot_index,
        None,
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap()
    .entry
    else {
        panic!("expected the snapshot entry");
    };
    assert_eq!(
        snapshot.data,
        golem_common::model::oplog::PublicSnapshotData::Raw(
            golem_common::model::oplog::RawSnapshotData {
                data: large_payload,
                mime_type: "application/octet-stream".to_string(),
            }
        )
    );
    assert_eq!(
        snapshot.bootstrap,
        Some(OplogRegion {
            start: OplogIndex::from_u64(3),
            end: OplogIndex::from_u64(7),
        })
    );

    assert!(
        get_public_oplog_entry(
            Arc::new(PanicComponentService),
            oplog_service,
            &owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            large_log_index.next(),
            None,
            ClaimVisibility::Hidden,
        )
        .await
        .is_err()
    );
}

#[test]
async fn oplog_pages_end_at_the_byte_budget_and_resume_at_the_next_entry() {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("page-byte-budget").await;
    let mut indices = Vec::new();
    for size in [1000, 1000, 5000, 1000] {
        indices.push(oplog.add(log_entry(size)).await.unwrap());
    }
    oplog.commit(CommitLevel::Always).await.unwrap();

    let read_page = |from: OplogIndex| {
        get_public_oplog_page(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            from,
            page_limits(2500, 1_000_000),
            ClaimVisibility::Hidden,
        )
    };

    let first = read_page(OplogIndex::INITIAL).await.unwrap();
    assert_eq!(
        page_indices(&first.entries),
        vec![(indices[0], true), (indices[1], true)]
    );
    assert_eq!(first.next_oplog_index, indices[2]);

    // An entry larger than the budget still makes a page on its own.
    let second = read_page(first.next_oplog_index).await.unwrap();
    assert_eq!(page_indices(&second.entries), vec![(indices[2], true)]);
    assert_eq!(second.next_oplog_index, indices[3]);

    let third = read_page(second.next_oplog_index).await.unwrap();
    assert_eq!(page_indices(&third.entries), vec![(indices[3], true)]);
    assert_eq!(third.next_oplog_index, indices[3].next());
}

#[test]
async fn oplog_search_pages_share_the_byte_budget_across_chunks_and_count_only_matches() {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("search-byte-budget").await;
    let mut matching = Vec::new();
    for _ in 0..3 {
        oplog.add(log_entry(0)).await.unwrap();
        oplog.add(log_entry(2000)).await.unwrap();
        matching.push(
            oplog
                .add(OplogEntry::Log {
                    timestamp: Timestamp::now_utc(),
                    invocation: None,
                    parent_start_index: None,
                    level: LogLevel::Stderr,
                    context: "context".to_string(),
                    message: format!("needle {}", "y".repeat(1000)),
                    trace_context: None,
                })
                .await
                .unwrap(),
        );
    }
    oplog.commit(CommitLevel::Always).await.unwrap();

    let search = |from: OplogIndex| {
        search_public_oplog_page(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            from,
            PublicOplogPageLimits {
                count: 3,
                max_bytes: 2500,
                max_entry_bytes: 1_000_000,
            },
            "needle",
            ScanBudget::default(),
            ClaimVisibility::Hidden,
        )
    };

    // The 2000 byte log entries do not match and do not count against the budget, so the first
    // two matches fit, from different chunks, and the third match ends the page.
    let first = search(OplogIndex::INITIAL).await.unwrap();
    assert_eq!(
        page_indices(&first.entries),
        vec![(matching[0], true), (matching[1], true)]
    );
    assert_eq!(first.next_oplog_index, matching[2]);

    let second = search(first.next_oplog_index).await.unwrap();
    assert_eq!(page_indices(&second.entries), vec![(matching[2], true)]);
}

#[test]
async fn an_oplog_search_returns_at_most_count_matches_and_resumes_after_the_last() {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("search-count").await;
    let needle = || OplogEntry::Log {
        timestamp: Timestamp::now_utc(),
        invocation: None,
        parent_start_index: None,
        level: LogLevel::Stderr,
        context: "context".to_string(),
        message: "needle".to_string(),
        trace_context: None,
    };
    let first_index = oplog.add(log_entry(0)).await.unwrap();
    let mut matching = Vec::new();
    for _ in 0..4 {
        matching.push(oplog.add(needle()).await.unwrap());
    }
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(matching[0], first_index.next());

    // A first chunk of two entries finds one match. The search then reads only the one entry
    // that it still needs, not a full chunk, which would find two more matches.
    let page = |from: OplogIndex| {
        search_public_oplog_page(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            from,
            PublicOplogPageLimits {
                count: 2,
                max_bytes: 1_000_000,
                max_entry_bytes: 1_000_000,
            },
            "needle",
            ScanBudget::default(),
            ClaimVisibility::Hidden,
        )
    };
    let first = page(OplogIndex::INITIAL).await.unwrap();
    assert_eq!(
        page_indices(&first.entries),
        vec![(matching[0], true), (matching[1], true)]
    );
    assert_eq!(first.next_oplog_index, matching[2]);
    let second = page(first.next_oplog_index).await.unwrap();
    assert_eq!(
        page_indices(&second.entries),
        vec![(matching[2], true), (matching[3], true)]
    );

    // A guest search has the same limit, and still reads no entry after its pinned end.
    let query = CompiledQuery::parse("needle").unwrap();
    let guest = async |from: OplogIndex| {
        search_public_oplog(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            from,
            from,
            Some(matching[2]),
            2,
            &query,
            ScanBudget::default(),
            ClaimVisibility::Hidden,
            &mut UnrestrictedOwnerStarts,
        )
        .await
    };
    let first = guest(OplogIndex::INITIAL).await.unwrap();
    let indices = |entries: &[PublicOplogEntryWithIndex]| {
        entries
            .iter()
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>()
    };
    assert_eq!(indices(&first.entries), vec![matching[0], matching[1]]);
    assert_eq!(first.next_oplog_index, matching[2]);
    let second = guest(first.next_oplog_index).await.unwrap();
    assert_eq!(indices(&second.entries), vec![matching[2]]);
    assert_eq!(second.last_index, matching[2]);
}

#[test]
async fn component_revision_lookup_reads_past_its_batch_size() {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("revision-lookup").await;
    let mut indices = Vec::new();
    for i in 0..600 {
        let entry = if i == 300 {
            OplogEntry::SuccessfulUpdate {
                timestamp: Timestamp::now_utc(),
                target_revision: ComponentRevision::new(5).unwrap(),
                new_component_size: 100,
                new_total_linear_memory_size: None,
                new_active_plugins: HashSet::new(),
                snapshot_assisted_details: None,
                bootstrap: None,
            }
        } else {
            log_entry(0)
        };
        indices.push(oplog.add(entry).await.unwrap());
    }
    oplog.commit(CommitLevel::Always).await.unwrap();

    let revision_at = |index: OplogIndex| {
        find_component_revision_at(
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            index,
        )
    };
    // The lookup covers the entries before `start`, so the update applies from the next entry.
    assert_eq!(
        revision_at(indices[300]).await.unwrap(),
        ComponentRevision::INITIAL
    );
    assert_eq!(
        revision_at(indices[301]).await.unwrap(),
        ComponentRevision::new(5).unwrap()
    );
    assert_eq!(
        revision_at(indices[599].next().next()).await.unwrap(),
        ComponentRevision::new(5).unwrap()
    );
    assert_eq!(
        revision_at(OplogIndex::NONE).await.unwrap(),
        ComponentRevision::INITIAL
    );
}

/// A revision scan with a small allowance stops where it spent it, and a scan that continues from
/// that progress charges only the entries after it. The scans together charge each entry before
/// the target once, and give the revision that an unlimited scan gives. A progress after the
/// target is an invalid request.
#[test]
async fn a_revision_scan_continues_where_its_allowance_ended() {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("revision-scan-resume").await;
    let mut indices = Vec::new();
    for i in 0..600 {
        let entry = if i == 300 {
            OplogEntry::SuccessfulUpdate {
                timestamp: Timestamp::now_utc(),
                target_revision: ComponentRevision::new(5).unwrap(),
                new_component_size: 100,
                new_total_linear_memory_size: None,
                new_active_plugins: HashSet::new(),
                snapshot_assisted_details: None,
                bootstrap: None,
            }
        } else {
            log_entry(0)
        };
        indices.push(oplog.add(entry).await.unwrap());
    }
    oplog.commit(CommitLevel::Always).await.unwrap();
    let target = indices[599];
    let oplog_service: Arc<dyn OplogService> = oplog_service;
    let scan = |resume| {
        scan_component_revision_within(
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            target,
            resume,
            OplogScanAllowance {
                entries: 100,
                millis: u64::MAX,
            },
        )
    };

    let mut resume = None;
    let mut charged = Vec::new();
    let revision = loop {
        assert!(
            charged.len() < 20,
            "the scans make no progress: {charged:?}"
        );
        let (result, report) = scan(resume).await.unwrap();
        charged.push(report.charged_entries);
        match result {
            RevisionScan::Found(revision) => break revision,
            RevisionScan::Stopped(progress) => {
                assert!(report.exhausted);
                resume = Some(progress);
            }
        }
    };

    let before_target = target.as_u64() - 1;
    assert_eq!(charged.iter().sum::<u64>(), before_target, "{charged:?}");
    assert!(charged.iter().all(|entries| *entries <= 100), "{charged:?}");
    assert_eq!(revision, ComponentRevision::new(5).unwrap());
    assert_eq!(
        revision,
        scanned_revision(&oplog_service, &owned_agent_id, target)
            .await
            .unwrap()
    );
    let after_target = OplogRevisionScan {
        next_oplog_index: target.next(),
        component_revision: ComponentRevision::INITIAL,
    };
    assert!(matches!(
        scan(Some(after_target)).await,
        Err(WorkerExecutorError::InvalidRequest { .. })
    ));
}

/// A single-entry read without a component revision scans for it within its allowance. A small
/// allowance stops the read without an entry, at the point where the scan stopped; reads that
/// continue from the point charge each entry before the target once, and the last one gives the
/// entry that an unlimited read gives. A read with the revision charges nothing.
#[test]
async fn a_single_entry_read_continues_its_revision_scan_where_its_allowance_ended() {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("entry-read-resume").await;
    let mut indices = Vec::new();
    for i in 0..600 {
        let entry = if i == 300 {
            OplogEntry::SuccessfulUpdate {
                timestamp: Timestamp::now_utc(),
                target_revision: ComponentRevision::new(5).unwrap(),
                new_component_size: 100,
                new_total_linear_memory_size: None,
                new_active_plugins: HashSet::new(),
                snapshot_assisted_details: None,
                bootstrap: None,
            }
        } else {
            log_entry(i)
        };
        indices.push(oplog.add(entry).await.unwrap());
    }
    oplog.commit(CommitLevel::Always).await.unwrap();
    let target = indices[599];
    let oplog_service: Arc<dyn OplogService> = oplog_service;
    let read = |component_revision, resume| {
        read_public_oplog_entry_within(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            target,
            component_revision,
            resume,
            OplogScanAllowance {
                entries: 250,
                millis: u64::MAX,
            },
            ClaimVisibility::Hidden,
        )
    };

    let mut resume = None;
    let mut charged = Vec::new();
    let read_entry = loop {
        assert!(
            charged.len() < 10,
            "the reads make no progress: {charged:?}"
        );
        let result = read(None, resume).await.unwrap();
        charged.push(result.scan.charged_entries);
        match result.entry {
            Some(entry) => {
                assert!(!result.scan.exhausted);
                assert_eq!(
                    result.revision_scan,
                    OplogRevisionScan {
                        next_oplog_index: target,
                        component_revision: ComponentRevision::new(5).unwrap(),
                    }
                );
                break entry;
            }
            None => {
                assert!(result.scan.exhausted);
                assert!(result.revision_scan.next_oplog_index < target);
                resume = Some(result.revision_scan);
            }
        }
    };

    assert!(charged.len() > 1, "{charged:?}");
    assert_eq!(
        charged.iter().sum::<u64>(),
        target.as_u64() - 1,
        "{charged:?}"
    );
    let unlimited = get_public_oplog_entry(
        Arc::new(PanicComponentService),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        target,
        None,
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();
    assert_eq!(read_entry, unlimited);

    let with_revision = read(Some(ComponentRevision::new(5).unwrap()), None)
        .await
        .unwrap();
    assert_eq!(with_revision.entry, Some(unlimited));
    assert_eq!(with_revision.scan.charged_entries, 0);
}

/// A scan with entries left in its allowance reads at least one batch, also when its time is
/// spent before it starts, for example by the metadata reads before it. Otherwise each read that
/// continues from the point of the one before it stops at the same point.
#[test]
async fn a_revision_scan_without_time_left_reads_one_batch() {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("entry-read-no-time").await;
    let mut indices = Vec::new();
    for i in 0..300 {
        indices.push(oplog.add(log_entry(i)).await.unwrap());
    }
    oplog.commit(CommitLevel::Always).await.unwrap();
    let target = indices[299];
    let oplog_service: Arc<dyn OplogService> = oplog_service;

    let mut resume = None;
    let mut charged = Vec::new();
    loop {
        assert!(
            charged.len() < 10,
            "the reads make no progress: {charged:?}"
        );
        let read = read_public_oplog_entry_within(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            target,
            None,
            resume,
            OplogScanAllowance {
                entries: 100,
                millis: 0,
            },
            ClaimVisibility::Hidden,
        )
        .await
        .unwrap();
        charged.push(read.scan.charged_entries);
        if read.entry.is_some() {
            break;
        }
        resume = Some(read.revision_scan);
    }

    assert!(
        charged.iter().all(|entries| (1..=100).contains(entries)),
        "{charged:?}"
    );
    assert_eq!(
        charged.iter().sum::<u64>(),
        target.as_u64() - 1,
        "{charged:?}"
    );
}

#[test]
async fn a_cursor_carries_the_next_index_and_the_revision_and_a_stale_cursor_is_refused() {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("cursor-rule").await;
    let updated_revision = ComponentRevision::new(7).unwrap();
    let mut indices = Vec::new();
    for i in 0..13 {
        let entry = if i == 1 {
            OplogEntry::SuccessfulUpdate {
                timestamp: Timestamp::now_utc(),
                target_revision: updated_revision,
                new_component_size: 100,
                new_total_linear_memory_size: None,
                new_active_plugins: HashSet::new(),
                snapshot_assisted_details: None,
                bootstrap: None,
            }
        } else if i == 9 {
            OplogEntry::Log {
                timestamp: Timestamp::now_utc(),
                invocation: None,
                parent_start_index: None,
                level: LogLevel::Stderr,
                context: "context".to_string(),
                message: "needle".to_string(),
                trace_context: None,
            }
        } else {
            log_entry(0)
        };
        indices.push(oplog.add(entry).await.unwrap());
    }
    oplog.commit(CommitLevel::Always).await.unwrap();
    let last_index = *indices.last().unwrap();

    let budget = ScanBudget {
        entries: std::num::NonZeroU64::new(5).unwrap(),
        time: std::time::Duration::from_secs(600),
    };
    let search = |start: OplogIndex, revision: ComponentRevision| {
        search_public_oplog_page(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            revision,
            start,
            PublicOplogPageLimits {
                count: 3,
                max_bytes: 1_000_000,
                max_entry_bytes: 1_000_000,
            },
            "needle",
            budget,
            ClaimVisibility::Hidden,
        )
    };

    // A read without a cursor starts after the update, with the revision that the update set.
    let (start, revision) = oplog_page_start(
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        None,
        Some(indices[2]),
    )
    .await
    .unwrap();
    assert_eq!((start, revision), (indices[2], updated_revision));

    // The budget ends the first search after five entries, before the match. The page is empty,
    // and its cursor points to the first entry it did not read, with the revision and the hash of
    // the query.
    let first = search(start, revision).await.unwrap();
    assert!(first.entries.is_empty());
    let cursor = oplog_page_cursor(
        first.next_oplog_index,
        first.current_component_revision,
        first.last_index,
        test_fingerprint(),
        Some("needle"),
    )
    .expect("a page that ends before the last entry has a cursor");
    assert_eq!(
        cursor,
        OplogCursor {
            next_oplog_index: indices[7].as_u64(),
            current_component_revision: updated_revision.into(),
            query_hash: OplogCursor::query_hash(test_fingerprint(), Some("needle")),
        }
    );

    // A read of another query, or a read without a query, refuses the cursor.
    for query in [Some("needles"), Some(""), None] {
        assert_eq!(
            check_oplog_cursor_query(&owned_agent_id, test_fingerprint(), Some(&cursor), query),
            Err(WorkerExecutorError::StaleCursor {
                agent_id: owned_agent_id.agent_id,
                next_oplog_index: indices[7],
                reason: StaleCursorReason::QueryMismatch,
            }),
            "a read of {query:?} must refuse the cursor of a search for \"needle\""
        );
    }
    assert_eq!(
        check_oplog_cursor_query(
            &owned_agent_id,
            test_fingerprint(),
            Some(&cursor),
            Some("needle")
        ),
        Ok(())
    );
    // A search of the same query of another incarnation of the agent, which was deleted and
    // created again under the same ID, refuses the cursor.
    assert_eq!(
        check_oplog_cursor_query(
            &owned_agent_id,
            AgentFingerprint(Uuid::from_u128(0xf2)),
            Some(&cursor),
            Some("needle")
        ),
        Err(WorkerExecutorError::StaleCursor {
            agent_id: owned_agent_id.agent_id,
            next_oplog_index: indices[7],
            reason: StaleCursorReason::QueryMismatch,
        }),
        "a search of another incarnation must refuse the cursor"
    );

    // The cursor continues where the first search stopped, with the revision it carries.
    let (start, revision) = oplog_page_start(
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        Some(cursor),
        None,
    )
    .await
    .unwrap();
    assert_eq!((start, revision), (indices[7], updated_revision));
    let second = search(start, revision).await.unwrap();
    assert_eq!(page_indices(&second.entries), vec![(indices[9], true)]);
    let second_cursor = oplog_page_cursor(
        second.next_oplog_index,
        second.current_component_revision,
        second.last_index,
        test_fingerprint(),
        Some("needle"),
    )
    .expect("the budget ends the second search before the last entry");
    assert_eq!(second_cursor.next_oplog_index, indices[12].as_u64());
    assert_eq!(
        second_cursor.current_component_revision,
        u64::from(updated_revision)
    );

    // A page that reads the last entry has no cursor.
    let third = search(indices[12], updated_revision).await.unwrap();
    assert!(third.entries.is_empty());
    assert_eq!(
        oplog_page_cursor(
            third.next_oplog_index,
            third.current_component_revision,
            third.last_index,
            test_fingerprint(),
            Some("needle"),
        ),
        None
    );

    // A cursor at the last entry is valid; one past it never came from a page of this oplog.
    for (next_oplog_index, accepted) in [
        (last_index.as_u64(), true),
        (last_index.as_u64() + 1, false),
        (last_index.as_u64() + 1000, false),
    ] {
        let result = oplog_page_start(
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            Some(OplogCursor {
                next_oplog_index,
                current_component_revision: updated_revision.into(),
                query_hash: OplogCursor::query_hash(test_fingerprint(), Some("needle")),
            }),
            None,
        )
        .await;
        match result {
            Ok((start, _)) => {
                assert!(accepted, "a cursor at {next_oplog_index} must be refused");
                assert_eq!(start.as_u64(), next_oplog_index);
            }
            Err(error) => {
                assert!(!accepted, "a cursor at {next_oplog_index} must be accepted");
                assert_eq!(
                    error,
                    WorkerExecutorError::StaleCursor {
                        agent_id: owned_agent_id.agent_id,
                        next_oplog_index: OplogIndex::from_u64(next_oplog_index),
                        reason: StaleCursorReason::PastEnd {
                            last_oplog_index: last_index,
                        },
                    }
                );
            }
        }
    }

    // A cursor at index 0 starts at index 1, as `from` does.
    assert_eq!(
        oplog_page_start(
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            Some(OplogCursor {
                next_oplog_index: 0,
                current_component_revision: updated_revision.into(),
                query_hash: OplogCursor::query_hash(test_fingerprint(), Some("needle")),
            }),
            None,
        )
        .await,
        Ok((OplogIndex::INITIAL, updated_revision))
    );
}

/// Component service stub that serves the metadata of one component at every revision, for
/// entries whose rendering reads the agent type.
struct MetadataComponentService(Component);

#[async_trait]
impl ComponentService for MetadataComponentService {
    async fn get(
        &self,
        _engine: &wasmtime::Engine,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
        panic!("rendering must not load executable components")
    }

    async fn get_metadata(
        &self,
        _component_id: ComponentId,
        _forced_revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError> {
        Ok(self.0.clone())
    }

    async fn resolve_component(
        &self,
        _component_reference: String,
        _resolving_environment: EnvironmentId,
        _resolving_application: golem_common::model::application::ApplicationId,
        _resolving_account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        panic!("rendering must use the supplied component identity")
    }

    async fn all_cached_metadata(&self) -> Vec<Component> {
        Vec::new()
    }

    async fn invalidate_all_metadata_for_environment(&self, _environment_id: EnvironmentId) {}
}

fn metadata_component_service(owned_agent_id: &OwnedAgentId) -> Arc<dyn ComponentService> {
    Arc::new(MetadataComponentService(metadata_component(owned_agent_id)))
}

fn metadata_component(owned_agent_id: &OwnedAgentId) -> Component {
    Component {
        id: test_component_id(),
        revision: ComponentRevision::INITIAL,
        environment_id: owned_agent_id.environment_id,
        component_name: ComponentName("callers".to_string()),
        hash: golem_common::model::diff::Hash::empty(),
        application_id: golem_common::model::application::ApplicationId::new(),
        account_id: AccountId::new(),
        account_email: AccountEmail::new("test@golem"),
        application_name: "test-app".parse().unwrap(),
        environment_name: "test-env".parse().unwrap(),
        component_size: 100,
        metadata: golem_common::model::component_metadata::ComponentMetadata::from_parts(
            Default::default(),
            Vec::new(),
            Vec::new(),
            BTreeMap::new(),
        ),
        created_at: jiff::Timestamp::now(),
        wasm_hash: golem_common::model::diff::Hash::empty(),
        package_metadata: None,
        object_store_key: String::new(),
    }
}

fn external_tool_activation(
    tool_name: &ToolName,
) -> golem_common::model::tool::ToolActivationSnapshot {
    let source = ToolSource::Component {
        component_id: Default::default(),
        component_revision: ComponentRevision::INITIAL,
        component_name: "test:tool".try_into().unwrap(),
    };
    let mut activation = crate::test_tools::tool_activation(
        tool_name.clone(),
        source,
        golem_common::model::tool::ToolBindingOwner::AgentType {
            agent_type_name: "Test".parse().unwrap(),
        },
        Default::default(),
    );
    activation.registered_tool.owner_account_id = Default::default();
    activation.binding.parameters = NormalizedJsonValue::new(serde_json::Value::Null);
    activation
}

#[test]
async fn componentless_standalone_create_renders_without_component_metadata() {
    let (oplog_service, _, _) = open_test_oplog("componentless-standalone-create").await;
    let golem_common::model::agent::ResolvedOwnerContext::StandaloneTool(accepted) =
        crate::test_tools::standalone_owner()
    else {
        panic!("expected a standalone owner");
    };
    let agent_id = AgentId::standalone_tool_invocation(
        accepted.consumer.environment_id,
        17u32.try_into().unwrap(),
        accepted.invocation_id,
    );
    let owner = OwnedAgentId::new(accepted.consumer.environment_id, &agent_id);
    let mut create = crate::services::oplog::tests::create_test_entry(
        agent_id,
        AgentMode::Durable,
        ComponentRevision::INITIAL,
        owner.environment_id,
        accepted.consumer.account_id,
        Uuid::new_v4(),
    );
    let OplogEntry::Create { parameters, .. } = &mut create else {
        panic!("expected Create");
    };
    parameters.component_id = None;
    parameters.owner_kind = OwnerKind::StandaloneTool;
    parameters.agent_type_name = None;
    parameters.canonical_key = None;
    parameters.constructor_parameters = None;
    parameters.component_size = 0;
    parameters.initial_total_linear_memory_size = 0;
    parameters.standalone_tool = Some(accepted.clone());
    let public = PublicOplogEntry::from_oplog_entry(
        OplogIndex::INITIAL,
        create,
        oplog_service,
        Arc::new(PanicComponentService),
        &owner,
        AgentMode::Durable,
        None,
        OwnerKind::StandaloneTool,
        None,
        ComponentRevision::INITIAL,
        ClaimVisibility::Hidden,
        Some(&[]),
        None,
        &mut UnrestrictedOwnerStarts,
    )
    .await
    .unwrap();
    let PublicOplogEntry::Create(parameters) = public else {
        panic!("expected public Create");
    };
    assert_eq!(
        parameters.standalone_tool,
        Some(accepted.public(ClaimVisibility::Hidden))
    );
    assert_eq!(parameters.component_size, 0);
    assert_eq!(parameters.initial_total_linear_memory_size, 0);
    assert_eq!(parameters.created_by, accepted.consumer.account_id);
}

#[test]
async fn standalone_create_and_confirmed_checkpoint_use_persisted_activation() {
    use crate::preview2::golem_api_1_x::oplog as wit;
    use golem_common::base_model::component_metadata::ComponentProvisionConfig;
    use golem_common::model::component::PluginInstallationId;
    use golem_common::model::component::PluginPriority;
    use golem_common::model::oplog::{
        CreateParameters, OplogEnrichmentEntry, StandaloneToolInvocation,
    };
    use golem_common::model::plugin_registration::PluginRegistrationId;

    let (oplog_service, owner, _) = open_test_oplog("standalone-pinned-plugins").await;
    let plugin = InstalledPlugin {
        installation_id: PluginInstallationId::new(),
        installation_name: "test-installation".to_string(),
        environment_plugin_grant_id: Default::default(),
        priority: PluginPriority(7),
        parameters: BTreeMap::from([("destination".to_string(), "recorded".to_string())]),
        plugin_registration_id: Some(PluginRegistrationId::new()),
        plugin_name: "recorded-processor".to_string(),
        plugin_version: "1.0".to_string(),
        oplog_processor_component_id: Some(ComponentId::new()),
        oplog_processor_component_revision: Some(ComponentRevision::INITIAL),
        installed_by: AccountId::new(),
    };
    let tool_name = ToolName::try_from("grep").unwrap();
    let mut activation = external_tool_activation(&tool_name);
    activation.registered_tool.configuration.provision.plugins = vec![plugin.clone()];
    activation.registered_tool.configuration.provision.config =
        NormalizedJsonValue::new(serde_json::json!({"secret": "activation-config-marker"}));
    activation.registered_tool.configuration.provision.env =
        BTreeMap::from([("TOKEN".to_string(), "activation-secret-marker".to_string())]);
    let standalone = StandaloneToolInvocation {
        consumer: crate::test_tools::consumer_identity(owner.environment_id),
        tool_name,
        command_path: vec!["search".to_string()],
        invocation_id: Uuid::new_v4().into(),
        caller: crate::test_callers::sample_caller(),
        activation,
    };
    let mut metadata = make_agent_metadata(owner.agent_id, AccountId::new(), owner.environment_id);
    metadata.owner_kind = OwnerKind::StandaloneTool;
    metadata.agent_mode = AgentMode::Ephemeral;
    metadata.standalone_tool = Some(Box::new(standalone.clone()));
    let create = OplogEntry::Create {
        timestamp: Timestamp::from(1_000),
        parameters: Box::new(CreateParameters {
            component_id: Some(test_component_id()),
            agent_type_name: None,
            canonical_key: None,
            constructor_parameters: None,
            agent_id: owner.agent_id,
            owner_kind: OwnerKind::StandaloneTool,
            agent_mode: AgentMode::Ephemeral,
            component_revision: ComponentRevision::INITIAL,
            env: Vec::new(),
            environment_id: owner.environment_id,
            created_by: metadata.created_by,
            parent: None,
            component_size: 100,
            initial_total_linear_memory_size: 0,
            initial_active_plugins: [plugin.installation_id].into_iter().collect(),
            local_agent_config: Vec::new(),
            instance_id: metadata.fingerprint.0,
            create_request: metadata.create_request.clone(),
            standalone_tool: Some(Box::new(standalone.clone())),
            never_live: false,
        }),
    };
    let oplog = oplog_service
        .create(
            &mut oplog_service.lock_lifecycle(&owner.agent_id).await,
            &owner,
            AgentMode::Ephemeral,
            create.clone(),
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();
    let checkpoint = OplogEntry::OplogProcessorCheckpoint {
        timestamp: Timestamp::from(2_000),
        installation_id: plugin.installation_id,
        source_component_revision: ComponentRevision::INITIAL,
        target_agent_id: AgentId::random_reserved(),
        confirmed_up_to: OplogIndex::INITIAL,
        sending_up_to: OplogIndex::INITIAL,
        last_batch_start: OplogIndex::INITIAL,
        delivery: None,
    };
    let checkpoint_index = oplog.add(checkpoint.clone()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    let expected_plugin = PluginInstallationDescription {
        installation_id: plugin.installation_id,
        installation_name: plugin.installation_name.clone(),
        plugin_priority: plugin.priority,
        plugin_name: plugin.plugin_name.clone(),
        plugin_version: plugin.plugin_version.clone(),
        parameters: plugin.parameters.clone(),
    };

    for changed_installation in [false, true] {
        let mut component = metadata_component_service(&owner)
            .get_metadata(test_component_id(), Some(ComponentRevision::INITIAL))
            .await
            .unwrap();
        let mut replacement = plugin.clone();
        replacement.plugin_name = "replacement-processor".to_string();
        replacement.plugin_version = "2.0".to_string();
        replacement.parameters.clear();
        component.metadata =
            component
                .metadata
                .with_component_provision_config(ComponentProvisionConfig {
                    plugins: if changed_installation {
                        vec![replacement]
                    } else {
                        Vec::new()
                    },
                    ..Default::default()
                });
        let components = Arc::new(MetadataComponentService(component));
        for claims in [ClaimVisibility::Hidden, ClaimVisibility::Shown] {
            let page = get_public_oplog_page(
                components.clone(),
                oplog_service.clone(),
                &owner,
                AgentMode::Ephemeral,
                OplogRetention::FULL,
                test_component_id(),
                OwnerKind::StandaloneTool,
                None,
                ComponentRevision::INITIAL,
                OplogIndex::INITIAL,
                PublicOplogPageLimits {
                    count: 10,
                    max_bytes: 1_000_000,
                    max_entry_bytes: 1_000_000,
                },
                claims,
            )
            .await
            .unwrap();
            let entries = public_page_entries(&page.entries);
            assert_eq!(entries.len(), 2);
            let PublicOplogPageEntry::Included(created) = &entries[0] else {
                panic!("expected Create");
            };
            let PublicOplogEntry::Create(params) = &created.entry else {
                panic!("expected Create");
            };
            assert_eq!(
                params.initial_active_plugins,
                [expected_plugin.clone()].into_iter().collect()
            );
            assert_eq!(params.standalone_tool, Some(standalone.public(claims)));
            let wire: wit::PublicOplogEntry = created.entry.clone().try_into().unwrap();
            let wit::PublicOplogEntry::Create(wire) = wire else {
                panic!("expected WIT Create");
            };
            let identity = wire.standalone_tool.unwrap();
            assert_eq!(identity.tool_name, standalone.tool_name.to_string());
            assert_eq!(identity.command_path, standalone.command_path);
            let wit::PublicPrincipal::User(user) = identity.caller.original else {
                panic!("expected the original user");
            };
            assert_eq!(user.pair.subject, "user-1");
            assert_eq!(identity.caller.tokens.len(), 2);
            assert_eq!(
                params
                    .standalone_tool
                    .as_ref()
                    .unwrap()
                    .caller
                    .original
                    .claims()
                    .is_some(),
                claims.is_shown()
            );
            let json = serde_json::to_string(&created.entry).unwrap();
            for forbidden in [
                "activation-config-marker",
                "activation-secret-marker",
                "registeredTool",
            ] {
                assert!(
                    !json.contains(forbidden),
                    "public Create exposes {forbidden}"
                );
            }
            let PublicOplogPageEntry::Included(confirmed) = &entries[1] else {
                panic!("expected checkpoint");
            };
            let PublicOplogEntry::OplogProcessorCheckpoint(params) = &confirmed.entry else {
                panic!("expected checkpoint");
            };
            assert_eq!(params.plugin, expected_plugin);

            // A checkpoint read needs only the persisted activation, not component metadata.
            let single = get_public_oplog_entry(
                Arc::new(PanicComponentService),
                oplog_service.clone(),
                &owner,
                AgentMode::Ephemeral,
                test_component_id(),
                OwnerKind::StandaloneTool,
                None,
                checkpoint_index,
                Some(ComponentRevision::new(9).unwrap()),
                claims,
            )
            .await
            .unwrap();
            assert_eq!(single.entry, confirmed.entry);
            let wire: wit::PublicOplogEntry = single.entry.clone().try_into().unwrap();
            let wit::PublicOplogEntry::OplogProcessorCheckpoint(wire) = wire else {
                panic!("expected WIT checkpoint");
            };
            assert_eq!(wire.plugin.plugin_name, plugin.plugin_name);
            let restored: OplogEnrichmentEntry = single.entry.try_into().unwrap();
            assert_eq!(restored, checkpoint.clone().into());
        }
    }

    // Raw guest projections preserve the identity but cannot carry activation or caller claims.
    let raw: wit::OplogEntry = create.try_into().unwrap();
    let mut projection = OplogEnrichmentEntry::try_from(raw).unwrap();
    let OplogEnrichmentEntry::CreateProjection { parameters, .. } = &mut projection else {
        panic!("expected raw Create projection");
    };
    assert_eq!(
        parameters.standalone_tool,
        Some(standalone.public(ClaimVisibility::Hidden))
    );
    parameters.owner_kind = OwnerKind::ComponentAgent;
    let enriched = PublicOplogEntry::from_enrichment_entry(
        OplogIndex::INITIAL,
        projection,
        oplog_service,
        metadata_component_service(&owner),
        &owner,
        AgentMode::Ephemeral,
        test_component_id(),
        OwnerKind::StandaloneTool,
        None,
        ComponentRevision::INITIAL,
        ClaimVisibility::Hidden,
        Some(&[plugin]),
        None,
        &mut UnrestrictedOwnerStarts,
    )
    .await
    .unwrap();
    let PublicOplogEntry::Create(params) = enriched else {
        panic!("expected enriched Create");
    };
    assert_eq!(
        params.initial_active_plugins,
        [expected_plugin].into_iter().collect()
    );
}

/// The recorded invocation kinds that carry a caller, each with `caller`.
fn invocation_payloads_with_caller(
    owned_agent_id: &OwnedAgentId,
    caller: &golem_common::model::caller::Caller,
) -> Vec<AgentInvocationPayload> {
    let tool_name = ToolName::try_from("grep").unwrap();
    vec![
        AgentInvocationPayload::AgentMethod {
            method_name: "run".to_string(),
            input: SchemaValue::Record { fields: Vec::new() }
                .try_into()
                .unwrap(),
            allow_streams: false,
            caller: caller.clone(),
            parent_invocation: None,
            scope_card: None,
        },
        AgentInvocationPayload::ExternalTool {
            tool_name: tool_name.clone(),
            command_path: vec!["search".to_string()],
            input: Box::new(TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::tuple(Vec::new())),
                SchemaValue::Tuple {
                    elements: Vec::new(),
                },
            )),
            stdin: false,
            stdout: false,
            stderr: false,
            activation: Box::new(external_tool_activation(&tool_name)),
            caller: caller.clone(),
            parent_invocation: None,
            scope_card: None,
            env_overlay: Default::default(),
            authority: None,
        },
        AgentInvocationPayload::ProcessOplogEntries {
            account_id: AccountId::new(),
            config: Vec::new(),
            metadata: golem_common::model::oplog::payload::types::AgentMetadataForGuests {
                agent_id: owned_agent_id.agent_id,
                agent_type_name: None,
                fingerprint: golem_common::model::AgentFingerprint(uuid::Uuid::nil()),
                args: Vec::new(),
                env: Vec::new(),
                config: BTreeMap::new(),
                status: golem_common::model::AgentStatus::Running,
                component_revision: ComponentRevision::INITIAL,
                retry_count: 0,
                environment_id: owned_agent_id.environment_id,
            },
            first_entry_index: OplogIndex::INITIAL,
            entries: Vec::new(),
            caller: caller.clone(),
        },
        AgentInvocationPayload::SaveSnapshot {
            caller: caller.clone(),
        },
    ]
}

/// Adds a started and a pending invocation entry for each payload, and returns the indexes of the
/// started entries.
async fn add_invocation_entries(
    oplog: &Arc<dyn crate::services::oplog::Oplog>,
    payloads: Vec<AgentInvocationPayload>,
) -> Vec<OplogIndex> {
    let mut started = Vec::new();
    for (ordinal, payload) in payloads.into_iter().enumerate() {
        let (operation, stored) = payload.into_stored();
        let bytes = golem_common::serialization::serialize(&stored).unwrap();
        let index = oplog
            .add(OplogEntry::AgentInvocationStarted {
                ancestors: Default::default(),
                timestamp: Timestamp::from(1_000),
                invocation_id: Uuid::from_u128(0x100 + ordinal as u128).into(),
                operation: Box::new(operation.clone()),
                payload: OplogPayload::SerializedInline {
                    bytes: bytes.clone(),
                    cached: None,
                },
                trace_id: golem_common::model::invocation_context::TraceId::generate(),
                trace_states: Vec::new(),
                invocation_context: Vec::new(),
                wallet_pin: Box::new(golem_common::model::card::InvocationWalletPin {
                    wallet_token: golem_common::model::card::WalletVersionToken {
                        wallet_id_hash: [0; 32],
                        generation: 0,
                    },
                    pinned_card_ids: Vec::new(),
                    scope_card_id: None,
                }),
            })
            .await
            .unwrap();
        started.push(index);
        oplog
            .add(OplogEntry::PendingAgentInvocation {
                ancestors: Default::default(),
                timestamp: Timestamp::from(1_000),
                not_before: None,
                invocation_id: Uuid::from_u128(0x200 + ordinal as u128).into(),
                operation: Box::new(operation),
                payload: OplogPayload::SerializedInline {
                    bytes,
                    cached: None,
                },
                trace_id: golem_common::model::invocation_context::TraceId::generate(),
                trace_states: Vec::new(),
                invocation_context: Vec::new(),
                caller_waits: true,
                creation_record: None,
            })
            .await
            .unwrap();
    }
    oplog.commit(CommitLevel::Always).await.unwrap();
    started
}

fn public_invocation(entry: &PublicOplogEntry) -> &PublicAgentInvocation {
    match entry {
        PublicOplogEntry::AgentInvocationStarted(params) => &params.invocation,
        PublicOplogEntry::PendingAgentInvocation(params) => &params.invocation,
        other => panic!("expected an invocation entry, got {other:?}"),
    }
}

#[test]
async fn invocation_callers_render_through_public_oplog_api_and_wit() {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("invocation-callers").await;
    let caller = crate::test_callers::sample_caller();
    let payloads = invocation_payloads_with_caller(&owned_agent_id, &caller);
    let kinds = payloads.len();
    add_invocation_entries(&oplog, payloads).await;
    let components = metadata_component_service(&owned_agent_id);

    for claims in [ClaimVisibility::Hidden, ClaimVisibility::Shown] {
        let expected_caller = PublicCaller::new(&caller, claims);

        let chunk = get_public_oplog_chunk(
            components.clone(),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            OplogIndex::INITIAL,
            100,
            claims,
        )
        .await
        .unwrap();
        assert_eq!(chunk.entries.len(), 2 * kinds);
        for entry in &chunk.entries {
            assert_eq!(
                public_invocation(&entry.entry).caller(),
                Some(&expected_caller),
                "the caller of entry {}",
                entry.oplog_index
            );
        }

        // The page that the worker service reads holds the same callers, and the claims only
        // when they were asked for.
        let page = get_public_oplog_page(
            components.clone(),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            OplogIndex::INITIAL,
            PublicOplogPageLimits {
                count: 100,
                max_bytes: 1_000_000,
                max_entry_bytes: 1_000_000,
            },
            claims,
        )
        .await
        .unwrap();
        let encoded = page
            .entries
            .iter()
            .flat_map(|entry| entry.encode_to_vec())
            .collect::<Vec<u8>>();
        let holds_claims = encoded.windows(6).any(|window| window == b"\"deep\"");
        assert_eq!(holds_claims, claims == ClaimVisibility::Shown);
        let page_entries = public_page_entries(&page.entries);
        assert_eq!(page_entries.len(), 2 * kinds);
        for (page_entry, entry) in page_entries.iter().zip(&chunk.entries) {
            let PublicOplogPageEntry::Included(page_entry) = page_entry else {
                panic!("expected an included entry at {}", entry.oplog_index);
            };
            // An invocation without a recorded context gets a fresh root span on each read, so
            // the entries are compared by their index and their caller.
            assert_eq!(page_entry.oplog_index, entry.oplog_index);
            assert_eq!(
                public_invocation(&page_entry.entry).caller(),
                public_invocation(&entry.entry).caller()
            );
        }

        // Guests get both roles and the tokens, never the claims.
        for entry in chunk.entries {
            let wit_entry =
                crate::preview2::golem_api_1_x::oplog::PublicOplogEntry::try_from(entry.entry)
                    .unwrap();
            use crate::preview2::golem_api_1_x::oplog;
            let invocation = match wit_entry {
                oplog::PublicOplogEntry::AgentInvocationStarted(params) => params.invocation,
                oplog::PublicOplogEntry::PendingAgentInvocation(params) => params.invocation,
                other => panic!("expected an invocation entry, got {other:?}"),
            };
            let wit_caller = match invocation {
                oplog::AgentInvocation::AgentMethodInvocation(params) => params.caller,
                oplog::AgentInvocation::ExternalTool(params) => params.caller,
                oplog::AgentInvocation::ProcessOplogEntries(params) => params.caller,
                oplog::AgentInvocation::SaveSnapshot(params) => params.caller,
                other => panic!("unexpected invocation kind {other:?}"),
            };
            let oplog::PublicPrincipal::User(user) = wit_caller.original else {
                panic!("expected a user at the root");
            };
            assert_eq!(user.pair.subject, "user-1");
            let oplog::PublicPrincipal::Agent(agent) = wit_caller.immediate else {
                panic!("expected an agent as the immediate caller");
            };
            assert_eq!(agent.agent_type, "TestAgent");
            assert_eq!(wit_caller.tokens.len(), 2);
        }
    }
}

/// A user whose claims hold `size` bytes of padding.
fn user_with_claims_of_size(size: usize) -> golem_common::model::caller::Principal {
    golem_common::model::caller::Principal::User(golem_common::model::caller::UserPrincipal {
        pair: golem_common::model::caller::Pair::new("http://test-idp.com", "bob"),
        claims: golem_common::model::caller::Claims::from_json(format!(
            r#"{{"sub":"bob","padding":"{}"}}"#,
            "x".repeat(size)
        ))
        .unwrap(),
        authenticated_at: Timestamp::from(1_000),
    })
}

#[test]
async fn hidden_claims_do_not_make_an_oplog_entry_omitted() {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("large-claims").await;
    let caller = golem_common::model::caller::Caller::entry(user_with_claims_of_size(512 * 1024));
    let payloads = invocation_payloads_with_caller(&owned_agent_id, &caller);
    let started_index =
        add_invocation_entries(&oplog, payloads.into_iter().take(1).collect()).await[0];
    let components = metadata_component_service(&owned_agent_id);

    let page = |claims| {
        get_public_oplog_page(
            components.clone(),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            started_index,
            PublicOplogPageLimits {
                count: 1,
                max_bytes: 8 * 1024 * 1024,
                max_entry_bytes: 64 * 1024,
            },
            claims,
        )
    };

    let hidden = page(ClaimVisibility::Hidden).await.unwrap();
    assert_eq!(page_indices(&hidden.entries), vec![(started_index, true)]);

    let shown = page(ClaimVisibility::Shown).await.unwrap();
    assert_eq!(page_indices(&shown.entries), vec![(started_index, false)]);
    let PublicOplogPageEntry::Omitted(omitted) = &public_page_entries(&shown.entries)[0] else {
        unreachable!()
    };
    assert!(omitted.size > 512 * 1024);

    let full = get_public_oplog_entry(
        components.clone(),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        started_index,
        Some(omitted.component_revision),
        ClaimVisibility::Shown,
    )
    .await
    .unwrap();
    assert_eq!(
        public_invocation(&full.entry).caller(),
        Some(&PublicCaller::new(&caller, ClaimVisibility::Shown))
    );
}

/// A pending update and a queued manual update show their requester in both roles with its
/// tokens, with claims only when they are shown. The requester is not the caller of the queued
/// manual update. Guests get both roles through the WIT, never the claims.
#[test]
async fn pending_update_public_form_shows_the_requester() {
    use crate::preview2::golem_api_1_x::oplog;

    let (oplog_service, owned_agent_id, raw_oplog) = open_test_oplog("update-requester").await;
    let requester = crate::test_callers::sample_caller();
    let target_revision = ComponentRevision::new(2).unwrap();
    let admission_index = raw_oplog
        .add(OplogEntry::PendingUpdate {
            timestamp: Timestamp::from(1_000),
            description: UpdateDescription::Automatic { target_revision },
            update_attempt_index: None,
            requester: Box::new(requester.clone()),
        })
        .await
        .unwrap();
    let (operation, stored) = AgentInvocationPayload::ManualUpdate {
        target_revision,
        requester: requester.clone(),
    }
    .into_stored();
    raw_oplog
        .add(OplogEntry::PendingAgentInvocation {
            ancestors: Default::default(),
            timestamp: Timestamp::from(1_000),
            not_before: None,
            invocation_id: Uuid::from_u128(0x300).into(),
            operation: Box::new(operation),
            payload: OplogPayload::SerializedInline {
                bytes: golem_common::serialization::serialize(&stored).unwrap(),
                cached: None,
            },
            trace_id: golem_common::model::invocation_context::TraceId::generate(),
            trace_states: Vec::new(),
            invocation_context: Vec::new(),
            caller_waits: true,
            creation_record: None,
        })
        .await
        .unwrap();
    raw_oplog.commit(CommitLevel::Always).await.unwrap();
    let components = metadata_component_service(&owned_agent_id);

    for claims in [ClaimVisibility::Hidden, ClaimVisibility::Shown] {
        let expected = PublicCaller::new(&requester, claims);
        assert_eq!(expected.original.claims().is_some(), claims.is_shown());

        let chunk = get_public_oplog_chunk(
            components.clone(),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            OplogIndex::INITIAL,
            100,
            claims,
        )
        .await
        .unwrap();
        let mut seen = Vec::new();
        for entry in &chunk.entries {
            let wit_requester = match &entry.entry {
                PublicOplogEntry::PendingUpdate(params) => {
                    assert_eq!(params.requester, expected);
                    assert_eq!(params.update_attempt_index, admission_index);
                    seen.push("pending update");
                    let oplog::PublicOplogEntry::PendingUpdate(wit) =
                        oplog::PublicOplogEntry::try_from(entry.entry.clone()).unwrap()
                    else {
                        panic!("expected a WIT pending update");
                    };
                    wit.requester
                }
                PublicOplogEntry::PendingAgentInvocation(params) => {
                    let PublicAgentInvocation::ManualUpdate(manual) = &params.invocation else {
                        panic!("expected a manual update, got {:?}", params.invocation);
                    };
                    assert_eq!(manual.requester, expected);
                    assert_eq!(params.invocation.caller(), None);
                    seen.push("queued manual update");
                    let oplog::PublicOplogEntry::PendingAgentInvocation(wit) =
                        oplog::PublicOplogEntry::try_from(entry.entry.clone()).unwrap()
                    else {
                        panic!("expected a WIT pending invocation");
                    };
                    let oplog::AgentInvocation::ManualUpdate(wit) = wit.invocation else {
                        panic!("expected a WIT manual update");
                    };
                    wit.requester
                }
                _ => continue,
            };
            let oplog::PublicPrincipal::User(user) = wit_requester.original else {
                panic!("expected a user at the root of the requester");
            };
            assert_eq!(user.pair.subject, "user-1");
            let oplog::PublicPrincipal::Agent(agent) = wit_requester.immediate else {
                panic!("expected an agent as the immediate requester");
            };
            assert_eq!(agent.agent_type, "TestAgent");
            assert_eq!(wit_requester.tokens.len(), 2);
        }
        assert_eq!(seen, vec!["pending update", "queued manual update"]);
    }
}

/// The records of a control's effect, a simulated crash and a resume request show their requester in both roles
/// with its tokens, with claims only when they are shown, and keep their dropped region and
/// invocation. An internal effect shows no requester. Guests get both roles through the WIT,
/// never the claims.
#[test]
async fn control_records_public_forms_show_the_requester() {
    use crate::preview2::golem_api_1_x::oplog;

    let (oplog_service, owned_agent_id, raw_oplog) = open_test_oplog("control-requester").await;
    let requester = crate::test_callers::sample_caller();
    let cancelled = golem_common::model::InvocationId(Uuid::from_u128(0x301));
    let at = Timestamp::from(1_000);
    let dropped_region = OplogRegion {
        start: OplogIndex::from_u64(2),
        end: OplogIndex::from_u64(3),
    };
    for entry in [
        OplogEntry::Resumed {
            timestamp: at,
            requester: Some(Box::new(requester.clone())),
        },
        OplogEntry::SimulatedCrash {
            timestamp: at,
            requester: Box::new(requester.clone()),
        },
        OplogEntry::ResumeRequested {
            timestamp: at,
            requester: Box::new(requester.clone()),
        },
        OplogEntry::CancelPendingInvocation {
            timestamp: at,
            invocation_id: cancelled,
            requester: Some(Box::new(requester.clone())),
            removal_reason: None,
        },
        OplogEntry::Revert {
            timestamp: at,
            dropped_region: dropped_region.clone(),
            restored_revision: ComponentRevision::INITIAL,
            requester: Box::new(requester.clone()),
        },
        OplogEntry::Resumed {
            timestamp: at,
            requester: None,
        },
    ] {
        raw_oplog.add(entry).await.unwrap();
    }
    raw_oplog.commit(CommitLevel::Always).await.unwrap();
    let components = metadata_component_service(&owned_agent_id);

    for claims in [ClaimVisibility::Hidden, ClaimVisibility::Shown] {
        let expected = PublicCaller::new(&requester, claims);
        assert_eq!(expected.original.claims().is_some(), claims.is_shown());

        let chunk = get_public_oplog_chunk(
            components.clone(),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            OplogIndex::INITIAL,
            100,
            claims,
        )
        .await
        .unwrap();
        let mut seen = Vec::new();
        for entry in &chunk.entries {
            let wit = oplog::PublicOplogEntry::try_from(entry.entry.clone())
                .unwrap_or_else(|error| panic!("{:?}: {error}", entry.entry));
            let (name, public, wit_requester) = match (&entry.entry, wit) {
                (PublicOplogEntry::Resumed(params), oplog::PublicOplogEntry::Resumed(wit)) => {
                    ("resumed", params.requester.clone(), wit.requester)
                }
                (
                    PublicOplogEntry::SimulatedCrash(params),
                    oplog::PublicOplogEntry::SimulatedCrash(wit),
                ) => (
                    "simulated crash",
                    Some(params.requester.clone()),
                    Some(wit.requester),
                ),
                (
                    PublicOplogEntry::ResumeRequested(params),
                    oplog::PublicOplogEntry::ResumeRequested(wit),
                ) => (
                    "resume requested",
                    Some(params.requester.clone()),
                    Some(wit.requester),
                ),
                (
                    PublicOplogEntry::CancelPendingInvocation(params),
                    oplog::PublicOplogEntry::CancelPendingInvocation(wit),
                ) => {
                    assert_eq!(params.invocation_id, cancelled);
                    assert_eq!(Uuid::from(wit.invocation_id), cancelled.0);
                    ("cancel", params.requester.clone(), wit.requester)
                }
                (PublicOplogEntry::Revert(params), oplog::PublicOplogEntry::Revert(wit)) => {
                    assert_eq!(params.dropped_region, dropped_region);
                    (
                        "revert",
                        Some(params.requester.clone()),
                        Some(wit.requester),
                    )
                }
                _ => continue,
            };
            let Some(public) = public else {
                assert!(wit_requester.is_none(), "{name}");
                seen.push((name, false));
                continue;
            };
            assert_eq!(public, expected, "{name}");
            seen.push((name, true));
            let wit_requester = wit_requester.expect("the WIT form keeps the requester");
            let oplog::PublicPrincipal::User(user) = wit_requester.original else {
                panic!("expected a user at the root of the requester");
            };
            assert_eq!(user.pair.subject, "user-1");
            let oplog::PublicPrincipal::Agent(agent) = wit_requester.immediate else {
                panic!("expected an agent as the immediate requester");
            };
            assert_eq!(agent.agent_type, "TestAgent");
            assert_eq!(wit_requester.tokens.len(), 2);
        }
        assert_eq!(
            seen,
            vec![
                ("resumed", true),
                ("simulated crash", true),
                ("resume requested", true),
                ("cancel", true),
                ("revert", true),
                ("resumed", false),
            ]
        );
    }
}

/// A range read shows the claims of a caller exactly when the reader asks for them, as a page
/// read does.
#[test]
async fn an_oplog_range_read_shows_claims_only_on_request() {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("range-claims").await;
    let caller = golem_common::model::caller::Caller::entry(user_with_claims_of_size(16));
    let payloads = invocation_payloads_with_caller(&owned_agent_id, &caller);
    let started_index =
        add_invocation_entries(&oplog, payloads.into_iter().take(1).collect()).await[0];
    let components = metadata_component_service(&owned_agent_id);

    for claims in [ClaimVisibility::Hidden, ClaimVisibility::Shown] {
        let page = get_public_oplog_range_page(
            components.clone(),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            test_fingerprint(),
            None,
            Some(started_index),
            started_index,
            PublicOplogPageLimits {
                count: 1,
                max_bytes: 1_000_000,
                max_entry_bytes: 1_000_000,
            },
            OplogScanAllowance {
                entries: 100,
                millis: 600_000,
            },
            claims,
        )
        .await
        .unwrap();
        let entries = public_page_entries(&page.entries);
        let PublicOplogPageEntry::Included(entry) = &entries[0] else {
            panic!("the range read leaves out the entry: {entries:?}");
        };
        assert_eq!(
            public_invocation(&entry.entry).caller(),
            Some(&PublicCaller::new(&caller, claims)),
            "{claims:?}"
        );
    }
}

/// The byte strings in the JSON form of a public entry: lists of `u8` values and binary payloads.
fn byte_strings(value: &serde_json::Value, out: &mut Vec<Vec<u8>>) {
    match value {
        serde_json::Value::Array(items) => {
            let as_u8 = |item: &serde_json::Value| {
                let number = match item {
                    serde_json::Value::Object(map) if map.get("kind") == Some(&"u8".into()) => {
                        map.get("value")
                    }
                    other => Some(other),
                };
                number
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|n| u8::try_from(n).ok())
            };
            match items.iter().map(as_u8).collect::<Option<Vec<u8>>>() {
                Some(bytes) if !bytes.is_empty() => out.push(bytes),
                _ => items.iter().for_each(|item| byte_strings(item, out)),
            }
        }
        serde_json::Value::Object(map) => map.values().for_each(|item| byte_strings(item, out)),
        _ => {}
    }
}

/// An oplog processor passes the raw entries of its batch to `enrich-oplog-entries`, and the
/// executor records that request in the processor's own oplog. The raw entries hold the claims of
/// the users who called the processed agent, so the public form of the `Start` entry, in REST and
/// in the WIT `get-oplog`, keeps only their indexes.
#[test]
async fn the_public_enrich_request_holds_no_raw_entries() {
    const MARKER: &str = "claimsmarker5e2b";
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("processor-agent").await;

    // The raw `agent-invocation-started` of the processed agent, as the processor's batch holds it.
    let bob = golem_common::model::caller::Caller::entry(
        golem_common::model::caller::Principal::User(golem_common::model::caller::UserPrincipal {
            pair: golem_common::model::caller::Pair::new("http://test-idp.com", "bob"),
            claims: golem_common::model::caller::Claims::from_json(format!(
                r#"{{"sub":"bob","email":"{MARKER}@mail.example"}}"#
            ))
            .unwrap(),
            authenticated_at: Timestamp::from(1_000),
        }),
    );
    let (operation, stored) = AgentInvocationPayload::AgentMethod {
        method_name: "run".to_string(),
        input: SchemaValue::Record { fields: Vec::new() }
            .try_into()
            .unwrap(),
        allow_streams: false,
        caller: bob,
        parent_invocation: None,
        scope_card: None,
    }
    .into_stored();
    let raw_started = OplogEntry::AgentInvocationStarted {
        ancestors: Default::default(),
        timestamp: Timestamp::from(1_000),
        invocation_id: Uuid::from_u128(0x100).into(),
        operation: Box::new(operation),
        payload: OplogPayload::Inline(Box::new(stored)),
        trace_id: golem_common::model::invocation_context::TraceId::generate(),
        trace_states: Vec::new(),
        invocation_context: Vec::new(),
        wallet_pin: Box::new(golem_common::model::card::InvocationWalletPin {
            wallet_token: golem_common::model::card::WalletVersionToken {
                wallet_id_hash: [0; 32],
                generation: 0,
            },
            pinned_card_ids: Vec::new(),
            scope_card_id: None,
        }),
    };
    // The batch entry the guest gets, and the entry the host decodes from the guest's call, as
    // `prepare_oplog_enrichment_entries` does.
    let wit_entry =
        crate::preview2::golem_api_1_x::oplog::OplogEntry::try_from(raw_started).unwrap();
    let enrichment = golem_common::model::oplog::OplogEnrichmentEntry::try_from(wit_entry).unwrap();
    let request_entry = golem_common::serialization::serialize(&enrichment).unwrap();

    // The recorded request of the processor's `enrich-oplog-entries` call.
    let request: golem_common::model::oplog::HostRequest =
        golem_common::model::oplog::HostRequestGolemApiOplogEnrich {
            environment_id: owned_agent_id.environment_id(),
            agent_id: owned_agent_id.agent_id,
            entries: vec![(5, request_entry)],
            component_revision: 0,
        }
        .into();
    let request_payload = oplog_service
        .upload_payload(&owned_agent_id, AgentMode::Durable, &request)
        .await
        .unwrap();
    let start_index = oplog
        .add(OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: None,
            function_name: HostFunctionName::GolemApiEnrichOplogEntries,
            invocation_id: None,
            observational_owner: None,
            request: Some(request_payload),
            durable_function_type: DurableFunctionType::ReadLocal,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        })
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    let raw = oplog_service
        .read_exact(
            TEST_READ,
            &owned_agent_id,
            AgentMode::Durable,
            start_index,
            Into::<u64>::into(start_index),
        )
        .await
        .unwrap();
    let components: Arc<dyn ComponentService> = Arc::new(PanicComponentService);
    for (index, raw_entry) in raw {
        // The public form that a REST reader without `include=claims` gets.
        let mut public_entry = PublicOplogEntry::from_oplog_entry(
            index,
            raw_entry,
            oplog_service.clone(),
            components.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::OplogProcessor,
            None,
            ComponentRevision::INITIAL,
            ClaimVisibility::Hidden,
            None,
            None,
            &mut UnrestrictedOwnerStarts,
        )
        .await
        .unwrap();

        // The guest form that `get-oplog` gives to a guest that reads the processor's oplog.
        let wit_entry =
            crate::preview2::golem_api_1_x::oplog::PublicOplogEntry::try_from(public_entry.clone())
                .unwrap();
        let crate::preview2::golem_api_1_x::oplog::PublicOplogEntry::Start(wit_start) = wit_entry
        else {
            panic!("expected a Start entry");
        };
        let wit_request =
            golem_schema::schema::wit::decode_typed(wit_start.request.as_ref().unwrap()).unwrap();
        let mut wit_bytes = Vec::new();
        byte_strings(
            &serde_json::to_value(wit_request.value()).unwrap(),
            &mut wit_bytes,
        );
        let wit_leaked = wit_bytes
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .filter(|text| text.contains(MARKER))
            .count();

        public_entry.redact_host_managed_values_for_external();
        let json = serde_json::to_value(&public_entry).unwrap();
        let mut bytes = Vec::new();
        byte_strings(&json, &mut bytes);
        let leaked = bytes
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .filter(|text| text.contains(MARKER))
            .collect::<Vec<_>>();
        assert!(
            leaked.is_empty(),
            "the REST form of entry {index} holds the claims"
        );
        assert_eq!(
            wit_leaked, 0,
            "the WIT form of entry {index} holds the claims"
        );
        let request = &json["request"].to_string();
        assert!(request.contains('5'), "the entry index is kept: {request}");
    }
}

#[test]
async fn an_oplog_range_read_stops_at_its_end_and_accounts_its_scan() {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("range-read").await;
    let updated_revision = ComponentRevision::new(4).unwrap();
    let mut indices = Vec::new();
    for i in 0..12 {
        let entry = if i == 2 {
            OplogEntry::SuccessfulUpdate {
                timestamp: Timestamp::now_utc(),
                target_revision: updated_revision,
                new_component_size: 100,
                new_total_linear_memory_size: None,
                new_active_plugins: HashSet::new(),
                snapshot_assisted_details: None,
                bootstrap: None,
            }
        } else {
            log_entry(0)
        };
        indices.push(oplog.add(entry).await.unwrap());
    }
    oplog.commit(CommitLevel::Always).await.unwrap();
    let allowance = |entries| OplogScanAllowance {
        entries,
        millis: 600_000,
    };
    let read = |cursor: Option<OplogCursor>, from: OplogIndex, to: OplogIndex, count, a| {
        get_public_oplog_range_page(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            test_fingerprint(),
            cursor,
            Some(from),
            to,
            PublicOplogPageLimits {
                count,
                max_bytes: 1_000_000,
                max_entry_bytes: 1_000_000,
            },
            a,
            ClaimVisibility::Hidden,
        )
    };
    let (from, to) = (indices[5], indices[8]);
    // The entries before `from` count against the allowance: they hold the revision at `from`.
    let charged_before = from.as_u64() - 1;

    // A page of two, then a page that ends at `to`, though the oplog goes on.
    let first = read(None, from, to, 2, allowance(100)).await.unwrap();
    assert_eq!(
        page_indices(&first.entries),
        vec![(indices[5], true), (indices[6], true)]
    );
    assert_eq!(first.scan.charged_entries, charged_before + 2);
    assert!(!first.scan.exhausted);
    let cursor = first.next.clone().expect("the range goes on");
    assert_eq!(cursor.next_oplog_index, indices[7].as_u64());
    assert_eq!(
        cursor.current_component_revision,
        u64::from(updated_revision)
    );
    let second = read(Some(cursor), from, to, 10, allowance(100))
        .await
        .unwrap();
    assert_eq!(
        page_indices(&second.entries),
        vec![(indices[7], true), (indices[8], true)]
    );
    assert_eq!(second.next, None);
    assert_eq!(second.scan.charged_entries, 2);
    assert!(!second.scan.exhausted);
    assert!(second.last_index > to);

    // Exactly the allowance completes the range; one entry less stops before `to`.
    let exact = read(None, from, to, 10, allowance(charged_before + 4))
        .await
        .unwrap();
    assert_eq!(exact.entries.len(), 4);
    assert_eq!((exact.next, exact.scan.exhausted), (None, false));
    let short = read(None, from, to, 10, allowance(charged_before + 3))
        .await
        .unwrap();
    assert_eq!(short.entries.len(), 3);
    assert!(short.scan.exhausted);
    assert_eq!(
        short.next.map(|cursor| cursor.next_oplog_index),
        Some(to.as_u64())
    );

    // A page that its byte limit cuts short is charged with every entry that it read.
    let cut = get_public_oplog_range_page(
        Arc::new(PanicComponentService),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        test_fingerprint(),
        None,
        Some(from),
        to,
        PublicOplogPageLimits {
            count: 10,
            max_bytes: 1,
            max_entry_bytes: 1_000_000,
        },
        allowance(100),
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();
    assert_eq!(page_indices(&cut.entries), vec![(indices[5], true)]);
    assert_eq!(cut.scan.charged_entries, charged_before + 4);
    assert_eq!(
        cut.next.map(|cursor| cursor.next_oplog_index),
        Some(indices[6].as_u64())
    );

    // The allowance runs out while the read looks for the revision at `from`: no page, no cursor.
    let before = read(None, from, to, 10, allowance(2)).await.unwrap();
    assert!(before.entries.is_empty());
    assert_eq!((before.next, before.scan.exhausted), (None, true));

    // A cursor outside the range, or a range that ends before it starts, is refused.
    let outside = OplogCursor {
        next_oplog_index: indices[9].as_u64(),
        current_component_revision: updated_revision.into(),
        query_hash: OplogCursor::query_hash(test_fingerprint(), None),
    };
    assert!(
        read(Some(outside), from, to, 10, allowance(100))
            .await
            .is_err()
    );
    assert!(read(None, to, from, 10, allowance(100)).await.is_err());

    let cursor_at = |next: OplogIndex| OplogCursor {
        next_oplog_index: next.as_u64(),
        current_component_revision: updated_revision.into(),
        query_hash: OplogCursor::query_hash(test_fingerprint(), None),
    };
    // A cursor before `from` is refused too.
    assert!(matches!(
        read(Some(cursor_at(indices[4])), from, to, 10, allowance(100)).await,
        Err(WorkerExecutorError::InvalidRequest { .. })
    ));
    // A cursor at `from` is inside the range: the page reads from `from`.
    let at_from = read(Some(cursor_at(from)), from, to, 1, allowance(100))
        .await
        .unwrap();
    assert_eq!(page_indices(&at_from.entries), vec![(from, true)]);
    // A cursor at `to` reads the last entry of the range, and the range ends.
    let last = read(Some(cursor_at(to)), from, to, 10, allowance(100))
        .await
        .unwrap();
    assert_eq!(page_indices(&last.entries), vec![(to, true)]);
    assert_eq!(last.next, None);

    // A range of one entry gives that entry, and the range ends.
    let single = read(None, from, from, 10, allowance(100)).await.unwrap();
    assert_eq!(page_indices(&single.entries), vec![(from, true)]);
    assert_eq!(single.next, None);

    // A range from index 0 starts at index 1.
    let from_zero = read(None, OplogIndex::NONE, indices[1], 10, allowance(100))
        .await
        .unwrap();
    assert_eq!(
        page_indices(&from_zero.entries),
        indices[..2]
            .iter()
            .map(|index| (*index, true))
            .collect::<Vec<_>>()
    );

    // A range whose end is after the last entry ends at the last entry.
    let past_end = OplogIndex::from_u64(indices[11].as_u64() + 5);
    let tail = read(None, indices[9], past_end, 10, allowance(100))
        .await
        .unwrap();
    assert_eq!(
        page_indices(&tail.entries),
        indices[9..]
            .iter()
            .map(|index| (*index, true))
            .collect::<Vec<_>>()
    );
    assert_eq!(tail.next, None);

    // The allowance runs out exactly at the end of the revision lookup: no entry, and a cursor at
    // `from`, so the caller can continue with a new allowance.
    let spent = read(None, from, to, 10, allowance(charged_before))
        .await
        .unwrap();
    assert!(spent.entries.is_empty());
    assert!(spent.scan.exhausted);
    assert_eq!(
        spent.next.map(|cursor| cursor.next_oplog_index),
        Some(from.as_u64())
    );

    // A page of no entries reads no entry.
    let none = read(None, from, to, 0, allowance(100)).await.unwrap();
    assert!(none.entries.is_empty(), "{:?}", none.entries);
    assert_eq!(none.scan.charged_entries, charged_before);
}

/// The grant of a guest search batch covers `page_size` indexes from the cursor. A batch whose
/// start the retained start moved reads from its start, and only the indexes of the window at or
/// after it: its budget is that part of the window, or the configured budget when that is
/// smaller. A start after the window moves the cursor to the start and reads nothing.
#[test]
fn a_guest_search_batch_reads_only_the_part_of_its_window_from_its_start() {
    #[derive(Debug, PartialEq)]
    enum Batch {
        SkipTo(u64),
        Read { start: u64, entries: u64 },
    }
    let configured = |entries: u64| ScanBudget {
        entries: std::num::NonZeroU64::new(entries).unwrap(),
        time: std::time::Duration::from_secs(7),
    };
    let batch = |window_start: u64, page_size: u64, start: u64, configured_entries: u64| {
        match guest_search_batch(
            OplogIndex::from_u64(window_start),
            std::num::NonZeroU64::new(page_size).unwrap(),
            OplogIndex::from_u64(start),
            configured(configured_entries),
        ) {
            GuestSearchBatch::SkipTo(start) => Batch::SkipTo(start.as_u64()),
            GuestSearchBatch::Read { start, budget } => {
                assert_eq!(budget.time, std::time::Duration::from_secs(7));
                Batch::Read {
                    start: start.as_u64(),
                    entries: budget.entries.get(),
                }
            }
        }
    };

    // A start inside the window reads from the start, with a budget of the rest of the window.
    assert_eq!(
        batch(1, 100, 1, 1000),
        Batch::Read {
            start: 1,
            entries: 100
        }
    );
    assert_eq!(
        batch(1, 100, 50, 1000),
        Batch::Read {
            start: 50,
            entries: 51
        }
    );
    assert_eq!(
        batch(1, 100, 100, 1000),
        Batch::Read {
            start: 100,
            entries: 1
        }
    );
    assert_eq!(
        batch(201, 100, 300, 1000),
        Batch::Read {
            start: 300,
            entries: 1
        }
    );
    assert_eq!(
        batch(5, 1, 5, 1000),
        Batch::Read {
            start: 5,
            entries: 1
        }
    );
    // A configured budget below the rest of the window stays.
    assert_eq!(
        batch(1, 100, 50, 10),
        Batch::Read {
            start: 50,
            entries: 10
        }
    );
    // A start after the window moves the cursor to the start with no read.
    assert_eq!(batch(1, 100, 101, 1000), Batch::SkipTo(101));
    assert_eq!(batch(201, 100, 301, 1000), Batch::SkipTo(301));
    assert_eq!(batch(1, 100, 5000, 1000), Batch::SkipTo(5000));
    assert_eq!(batch(5, 1, 6, 1000), Batch::SkipTo(6));
}

#[test]
fn a_range_read_never_gets_more_than_the_configured_allowance() {
    let configured = ScanBudget {
        entries: std::num::NonZeroU64::new(50).unwrap(),
        time: std::time::Duration::from_secs(5),
    };
    assert_eq!(
        oplog_range_allowance(None, configured),
        OplogScanAllowance {
            entries: 50,
            millis: 5000
        }
    );
    assert_eq!(
        oplog_range_allowance(
            Some(OplogScanAllowance {
                entries: 7,
                millis: 9000
            }),
            configured
        ),
        OplogScanAllowance {
            entries: 7,
            millis: 5000
        }
    );
    assert_eq!(
        oplog_range_allowance(
            Some(OplogScanAllowance {
                entries: 0,
                millis: 0
            }),
            configured
        ),
        OplogScanAllowance {
            entries: 0,
            millis: 0
        }
    );
}

/// The single-entry read takes the component revision of an entry from the status of the agent,
/// and not from a scan of the oplog up to the entry. Both give the same revision at each entry
/// after the `Create` entry: with no update, after an update, after a revert that drops the
/// update, and in an oplog whose retained start is after the update and after the revert. At the
/// `Create` entry, the status gives the revision of the `Create` entry.
#[test]
async fn the_status_gives_the_component_revision_that_a_scan_gives() {
    use crate::services::oplog::retention::{RetentionOplogService, advance_oplog_retention};
    use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;
    use crate::worker::status::{component_revision_at, update_status_with_new_entries};
    use golem_common::model::caller::Caller;

    let key_value_storage = Arc::new(InMemoryKeyValueStorage::new());
    let primary = PrimaryOplogService::new(
        Arc::new(InMemoryIndexedStorage::new()),
        Arc::new(InMemoryBlobStorage::new()),
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let oplog_service: Arc<dyn OplogService> = Arc::new(RetentionOplogService::new(
        Arc::new(primary),
        key_value_storage.clone(),
    ));
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 1);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&agent_id).await,
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, AccountId::new(), environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let revision = |value: u64| ComponentRevision::new(value).unwrap();
    let created = revision(3);
    let update = |target: u64| {
        OplogEntry::pending_update(
            UpdateDescription::Automatic {
                target_revision: revision(target),
            },
            None,
            Box::new(Caller::anonymous()),
        )
    };
    let successful = |target: u64| {
        OplogEntry::successful_update(revision(target), 100, None, HashSet::new(), None, None)
    };
    let entries: BTreeMap<OplogIndex, OplogEntry> = [
        create_entry_with_revision(&owned_agent_id, created, None),
        log_entry(2),
        update(4),
        successful(4),
        log_entry(5),
        OplogEntry::revert(
            OplogRegion::from_range(3..=5),
            created,
            Box::new(Caller::anonymous()),
        ),
        log_entry(7),
        update(6),
        successful(6),
        log_entry(10),
        log_entry(11),
    ]
    .into_iter()
    .enumerate()
    .map(|(position, entry)| (OplogIndex::from_u64(position as u64 + 1), entry))
    .collect();
    for entry in entries.values() {
        oplog.add(entry.clone()).await.unwrap();
    }
    oplog.commit(CommitLevel::Always).await.unwrap();
    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap()
    .expect("a fold from the beginning");
    let from_status =
        |index: u64| component_revision_at(&status, created, OplogIndex::from_u64(index));
    let scanned = async |index: u64| {
        let retention = oplog_service
            .retention(&owned_agent_id, AgentMode::Durable)
            .await
            .unwrap();
        find_component_revision_at(
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            retention,
            OplogIndex::from_u64(index),
        )
        .await
        .unwrap()
    };
    let advance = async |to: u64| {
        advance_oplog_retention(
            key_value_storage.as_ref(),
            oplog_service.as_ref(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogIndex::from_u64(to),
        )
        .await
        .unwrap()
    };

    assert_eq!(
        [1, 2, 4, 5, 6, 7, 9, 10, 11].map(from_status),
        [3, 3, 3, 4, 4, 3, 3, 6, 6].map(revision),
        "the revision at each index: the Create entry, no update, after the update, after the \
         revert and after the second update"
    );
    for index in 2..=11 {
        assert_eq!(from_status(index), scanned(index).await, "at {index}");
    }
    advance(7).await;
    for index in 7..=11 {
        assert_eq!(
            from_status(index),
            scanned(index).await,
            "at {index}, with the retained start after the revert"
        );
    }
    advance(10).await;
    for index in 10..=11 {
        assert_eq!(
            from_status(index),
            scanned(index).await,
            "at {index}, with the retained start after the second update"
        );
    }
}

#[test]
async fn public_reads_start_at_the_retained_start_and_refuse_an_earlier_start_as_expired() {
    use crate::services::oplog::retention::{RetentionOplogService, advance_oplog_retention};
    use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;
    use futures::{StreamExt, TryStreamExt};

    let key_value_storage = Arc::new(InMemoryKeyValueStorage::new());
    let primary = PrimaryOplogService::new(
        Arc::new(InMemoryIndexedStorage::new()),
        Arc::new(InMemoryBlobStorage::new()),
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let oplog_service: Arc<dyn OplogService> = Arc::new(RetentionOplogService::new(
        Arc::new(primary),
        key_value_storage.clone(),
    ));
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 1);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&agent_id).await,
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, AccountId::new(), environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let updated_revision = ComponentRevision::new(5).unwrap();
    futures::stream::iter(1..=10)
        .then(|index| {
            oplog.add(if index == 1 {
                create_entry_with_revision(&owned_agent_id, ComponentRevision::INITIAL, None)
            } else if index == 6 {
                OplogEntry::SuccessfulUpdate {
                    timestamp: Timestamp::now_utc(),
                    target_revision: updated_revision,
                    new_component_size: 100,
                    new_total_linear_memory_size: None,
                    new_active_plugins: HashSet::new(),
                    snapshot_assisted_details: None,
                    bootstrap: None,
                }
            } else {
                log_entry(index as usize)
            })
        })
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    let retained_start = OplogIndex::from_u64(4);
    advance_oplog_retention(
        key_value_storage.as_ref(),
        oplog_service.as_ref(),
        &owned_agent_id,
        AgentMode::Durable,
        retained_start,
    )
    .await
    .unwrap();
    let retention = oplog_service
        .retention(&owned_agent_id, AgentMode::Durable)
        .await
        .unwrap();
    let expired = WorkerExecutorError::oplog_expired(agent_id, retained_start);

    let page_start = |cursor: Option<OplogCursor>, from: Option<u64>| {
        oplog_page_start(
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            retention,
            cursor,
            from.map(OplogIndex::from_u64),
        )
    };
    assert_eq!(
        page_start(None, None).await,
        Ok((retained_start, ComponentRevision::INITIAL))
    );
    assert_eq!(
        page_start(None, Some(7)).await,
        Ok((OplogIndex::from_u64(7), updated_revision)),
        "the revision lookup reads from the retained start"
    );
    assert_eq!(
        page_start(None, Some(4)).await,
        Ok((retained_start, ComponentRevision::INITIAL))
    );
    assert_eq!(page_start(None, Some(3)).await, Err(expired.clone()));
    assert_eq!(
        page_start(None, Some(1)).await,
        Err(expired.clone()),
        "a page from the `Create` entry is expired"
    );
    assert_eq!(page_start(None, Some(0)).await, Err(expired.clone()));
    assert_eq!(
        page_start(
            Some(OplogCursor {
                next_oplog_index: 2,
                current_component_revision: ComponentRevision::INITIAL.into(),
                query_hash: OplogCursor::query_hash(test_fingerprint(), None),
            }),
            None,
        )
        .await,
        Err(expired.clone())
    );

    let page = get_public_oplog_page(
        Arc::new(PanicComponentService),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        retention,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        ComponentRevision::INITIAL,
        retained_start,
        // Two entries, because rendering the update at index 6 needs the component service.
        PublicOplogPageLimits {
            count: 2,
            max_bytes: 1_000_000,
            max_entry_bytes: 1_000_000,
        },
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();
    assert_eq!(
        page_indices(&page.entries),
        vec![
            (OplogIndex::from_u64(4), true),
            (OplogIndex::from_u64(5), true)
        ]
    );

    let entry = |index: u64| {
        get_public_oplog_entry(
            if index == 1 {
                metadata_component_service(&owned_agent_id)
            } else {
                Arc::new(PanicComponentService)
            },
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            OplogIndex::from_u64(index),
            None,
            ClaimVisibility::Hidden,
        )
    };
    assert_eq!(entry(3).await.unwrap_err(), expired);
    assert_eq!(entry(2).await.unwrap_err(), expired);
    assert_eq!(
        entry(1).await.map(|entry| entry.oplog_index),
        Ok(OplogIndex::INITIAL),
        "the single entry read serves the `Create` entry below the start"
    );
    assert_eq!(
        entry(4).await.map(|entry| entry.oplog_index),
        Ok(retained_start)
    );

    let page_from = |index: u64| {
        get_public_oplog_page(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            retention,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            OplogIndex::from_u64(index),
            PublicOplogPageLimits {
                count: 2,
                max_bytes: 1_000_000,
                max_entry_bytes: 1_000_000,
            },
            ClaimVisibility::Hidden,
        )
    };
    assert_eq!(
        page_from(3).await.err().expect("expired"),
        expired.clone(),
        "a page read below the start keeps the expired error"
    );
    assert_eq!(page_from(1).await.err().expect("expired"), expired.clone());
    let search = search_public_oplog_page(
        Arc::new(PanicComponentService),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        retention,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        ComponentRevision::INITIAL,
        OplogIndex::from_u64(2),
        PublicOplogPageLimits {
            count: 2,
            max_bytes: 1_000_000,
            max_entry_bytes: 1_000_000,
        },
        "anything",
        ScanBudget::default(),
        ClaimVisibility::Hidden,
    )
    .await
    .err()
    .expect("expired");
    assert_eq!(
        search, expired,
        "a search below the start keeps the expired error"
    );

    // A guest chunk is a page: a chunk from index 1 is expired, also with one entry.
    let guest_chunk = |count: usize| {
        get_public_oplog_chunk(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            retention,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            OplogIndex::INITIAL,
            count,
            ClaimVisibility::Hidden,
        )
    };
    assert_eq!(
        guest_chunk(1).await.err().expect("expired"),
        expired.clone(),
        "a guest chunk of the `Create` entry alone is expired"
    );
    assert_eq!(
        guest_chunk(2).await.err().expect("expired"),
        expired.clone()
    );

    // A new guest search starts at the retained start: it moves its start there and reads no
    // entry below it. A search that read a page before keeps its position.
    let (search_start, search_revision) =
        guest_search_start(retention, OplogIndex::INITIAL, None, |start| {
            scanned_revision(&oplog_service, &owned_agent_id, start)
        })
        .await
        .unwrap();
    assert_eq!(
        (search_start, search_revision),
        (retained_start, ComponentRevision::INITIAL)
    );
    assert_eq!(
        guest_search_start(retention, OplogIndex::from_u64(7), None, |start| {
            scanned_revision(&oplog_service, &owned_agent_id, start)
        },)
        .await,
        Ok((OplogIndex::from_u64(7), updated_revision))
    );
    assert_eq!(
        guest_search_start(
            retention,
            OplogIndex::from_u64(2),
            Some(updated_revision),
            |start| scanned_revision(&oplog_service, &owned_agent_id, start),
        )
        .await,
        Ok((OplogIndex::from_u64(2), updated_revision)),
        "a search that read a page before keeps its position"
    );
    // A guest gets the expired error of a read below the start as text in `internal-error`.
    // The text names the expired cause and the retained start.
    assert_eq!(
        guest_oplog_read_error(guest_chunk(1).await.err().expect("expired")),
        format!("The oplog of {agent_id} expired: it starts at index 4")
    );
    // An entry or a query without a public form keeps its own text, as before the readers
    // returned `WorkerExecutorError`.
    assert_eq!(
        guest_oplog_read_error(WorkerExecutorError::unknown("invalid query")),
        "invalid query"
    );
    // The guest `get-oplog` reads the retention itself. A new resource at the start finds the
    // revision there and reads from the start; at index 1 it is expired.
    let new_guest_chunk = async |from: u64| {
        get_guest_oplog_chunk(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            OplogIndex::from_u64(from),
            None,
            |start| scanned_revision(&oplog_service, &owned_agent_id, start),
            2,
            ClaimVisibility::Hidden,
            &mut UnrestrictedOwnerStarts,
        )
        .await
    };
    assert_eq!(
        new_guest_chunk(1).await.err(),
        Some(format!(
            "The oplog of {agent_id} expired: it starts at index 4"
        ))
    );
    let chunk = new_guest_chunk(4).await.unwrap();
    assert_eq!(
        (
            chunk.entries.first().map(|entry| entry.oplog_index),
            chunk.next_oplog_index
        ),
        (Some(retained_start), OplogIndex::from_u64(6))
    );
    // The guest `search-oplog` reads the retention itself. The first batch of a new search with
    // its cursor at index 1 reads from the retained start, and its first entry is there.
    let guest_search = search_guest_oplog(
        Arc::new(PanicComponentService),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        OplogIndex::INITIAL,
        Some(OplogIndex::from_u64(5)),
        10,
        None,
        |start| scanned_revision(&oplog_service, &owned_agent_id, start),
        "context",
        ScanBudget::default(),
        ClaimVisibility::Hidden,
        &mut UnrestrictedOwnerStarts,
    )
    .await
    .unwrap();
    assert_eq!(guest_search.next_oplog_index, OplogIndex::from_u64(6));
    assert_eq!(
        guest_search.entries.first().map(|entry| entry.oplog_index),
        Some(retained_start),
        "the first entry of a new search is at the retained start"
    );
    assert!(
        guest_search
            .entries
            .iter()
            .all(|entry| entry.oplog_index >= retained_start),
        "{:?}",
        guest_search.entries
    );

    let range_to = |from: Option<u64>, to: u64, cursor: Option<OplogCursor>| {
        get_public_oplog_range_page(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            retention,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            test_fingerprint(),
            cursor,
            from.map(OplogIndex::from_u64),
            OplogIndex::from_u64(to),
            PublicOplogPageLimits {
                count: 10,
                max_bytes: 1_000_000,
                max_entry_bytes: 1_000_000,
            },
            OplogScanAllowance {
                entries: 100,
                millis: 600_000,
            },
            ClaimVisibility::Hidden,
        )
    };
    let range_page = |from: u64, cursor: Option<OplogCursor>| range_to(Some(from), 5, cursor);
    let range = range_page(retained_start.as_u64(), None).await.unwrap();
    assert_eq!(
        page_indices(&range.entries),
        vec![
            (OplogIndex::from_u64(4), true),
            (OplogIndex::from_u64(5), true)
        ]
    );
    assert_eq!(
        range.scan.charged_entries, 2,
        "the recorded boundary revision needs no oplog entry read"
    );
    let range_expired = WorkerExecutorError::oplog_expired(agent_id, retained_start);
    assert_eq!(
        range_page(3, None).await.err(),
        Some(range_expired.clone()),
        "a range read from below the start is expired"
    );
    assert_eq!(range_page(1, None).await.err(), Some(range_expired.clone()));
    assert_eq!(
        range_page(
            1,
            Some(OplogCursor {
                next_oplog_index: 2,
                current_component_revision: ComponentRevision::INITIAL.into(),
                query_hash: OplogCursor::query_hash(test_fingerprint(), None),
            }),
        )
        .await
        .err(),
        Some(range_expired.clone()),
        "a cursor below the start is expired"
    );
    // A gRPC range page without `from` starts at the retained start. A `to` or a cursor below the
    // start is then expired, not a range that ends before its start or a cursor outside it.
    let cursor_at = |next: u64| OplogCursor {
        next_oplog_index: next,
        current_component_revision: ComponentRevision::INITIAL.into(),
        query_hash: OplogCursor::query_hash(test_fingerprint(), None),
    };
    let without_from = range_to(None, 5, None).await.unwrap();
    assert_eq!(
        (
            without_from.first_index_in_chunk,
            page_indices(&without_from.entries)
        ),
        (
            retained_start,
            vec![
                (OplogIndex::from_u64(4), true),
                (OplogIndex::from_u64(5), true)
            ]
        ),
        "a range without `from` starts at the retained start"
    );
    assert_eq!(
        range_to(None, 3, None).await.err(),
        Some(range_expired.clone()),
        "a range without `from` that ends below the start is expired"
    );
    assert_eq!(
        range_to(None, 5, Some(cursor_at(3))).await.err(),
        Some(range_expired.clone()),
        "a cursor below the start of a range without `from` is expired"
    );
    assert!(
        matches!(
            range_to(Some(5), 4, None).await,
            Err(WorkerExecutorError::InvalidRequest { .. })
        ),
        "a range at or after the start that ends before its start is not valid"
    );
    assert!(
        matches!(
            range_to(Some(5), 5, Some(cursor_at(4))).await,
            Err(WorkerExecutorError::InvalidRequest { .. })
        ),
        "a cursor at or after the start but before `from` is not valid"
    );
    // A `from` below the start is expired before the revision lookup, also when the allowance
    // runs out in the lookup.
    assert_eq!(
        get_public_oplog_range_page(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            retention,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            test_fingerprint(),
            None,
            Some(OplogIndex::from_u64(3)),
            OplogIndex::from_u64(5),
            PublicOplogPageLimits {
                count: 10,
                max_bytes: 1_000_000,
                max_entry_bytes: 1_000_000,
            },
            OplogScanAllowance {
                entries: 1,
                millis: 600_000,
            },
            ClaimVisibility::Hidden,
        )
        .await
        .err(),
        Some(range_expired)
    );
}

/// An oplog service with the retention layer, and an open oplog of one agent in it.
struct RetainedAttribution {
    key_value_storage: Arc<crate::storage::keyvalue::memory::InMemoryKeyValueStorage>,
    indexed_storage: Arc<crate::services::oplog::tests::ReadCountingIndexedStorage>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: OwnedAgentId,
    oplog: Arc<dyn Oplog>,
}

impl RetainedAttribution {
    async fn new() -> Self {
        let key_value_storage =
            Arc::new(crate::storage::keyvalue::memory::InMemoryKeyValueStorage::new());
        let indexed_storage =
            Arc::new(crate::services::oplog::tests::ReadCountingIndexedStorage::new());
        let primary = PrimaryOplogService::new(
            indexed_storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await;
        let oplog_service: Arc<dyn OplogService> = Arc::new(
            crate::services::oplog::retention::RetentionOplogService::new(
                Arc::new(primary),
                key_value_storage.clone(),
            ),
        );
        let environment_id = EnvironmentId::new();
        let agent_id = AgentId::from_parts(7, 1);
        let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
        let oplog = oplog_service
            .open(
                &mut oplog_service.lock_lifecycle(&agent_id).await,
                &owned_agent_id,
                AgentMode::Durable,
                None,
                make_agent_metadata(agent_id, AccountId::new(), environment_id),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                None,
            )
            .await
            .unwrap();
        Self {
            key_value_storage,
            indexed_storage,
            oplog_service,
            owned_agent_id,
            oplog,
        }
    }

    /// Adds an entity `Start` whose parent `Start` is `parent`.
    async fn add_entity_start(&self, parent: Option<OplogIndex>) -> OplogIndex {
        let entity_request = test_entity_request(
            &self.owned_agent_id,
            AgentEntity::Tool(ToolName::try_from("retained").unwrap()),
            EntityCallMode::Synchronous,
            None,
            "input".to_string().into_typed_schema_value().unwrap(),
            Default::default(),
        );
        self.oplog
            .add(OplogEntry::Start {
                timestamp: Timestamp::now_utc(),
                parent_start_index: parent,
                function_name: HostFunctionName::GolemEntityInvoke,
                invocation_id: None,
                observational_owner: None,
                request: Some(OplogPayload::Inline(Box::new(entity_request))),
                durable_function_type: DurableFunctionType::WriteLocal,
                span_started: None,
                denial: None,
                creation_record: None,
                tool_contract: None,
            })
            .await
            .unwrap()
    }

    async fn advance(&self, to: OplogIndex) {
        crate::services::oplog::retention::advance_oplog_retention(
            self.key_value_storage.as_ref(),
            self.oplog_service.as_ref(),
            &self.owned_agent_id,
            AgentMode::Durable,
            to,
        )
        .await
        .unwrap();
    }

    /// The attributions of `count` entries from `from`, read with the stored retention.
    async fn attributions(
        &self,
        from: OplogIndex,
        count: usize,
    ) -> Vec<PublicOplogEntryAttribution> {
        let retention = self
            .oplog_service
            .retention(&self.owned_agent_id, AgentMode::Durable)
            .await
            .unwrap();
        get_public_oplog_chunk(
            Arc::new(PanicComponentService),
            self.oplog_service.clone(),
            &self.owned_agent_id,
            AgentMode::Durable,
            retention,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            from,
            count,
            ClaimVisibility::Hidden,
        )
        .await
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.attribution)
        .collect()
    }
}

#[test]
async fn an_entry_whose_start_is_below_the_retained_start_has_the_agent_attribution() {
    let retained = RetainedAttribution::new().await;
    // Index 1 stays readable alone below the start, so the entity `Start` is at index 2.
    retained
        .oplog
        .add(create_entry_with_revision(
            &retained.owned_agent_id,
            ComponentRevision::INITIAL,
            None,
        ))
        .await
        .unwrap();
    let entity_start = retained.add_entity_start(None).await;
    assert_eq!(entity_start, OplogIndex::from_u64(2));
    let owned_log = retained
        .oplog
        .add(OplogEntry::Log {
            timestamp: Timestamp::now_utc(),
            invocation: None,
            parent_start_index: Some(entity_start),
            level: LogLevel::Stdout,
            context: "context".to_string(),
            message: "owned by the entity".to_string(),
            trace_context: None,
        })
        .await
        .unwrap();
    retained
        .oplog
        .add(OplogEntry::remove_retry_policy(
            Some(entity_start),
            None,
            "test-policy".to_string(),
        ))
        .await
        .unwrap();
    retained.oplog.commit(CommitLevel::Always).await.unwrap();
    let entity = |attributions: Vec<PublicOplogEntryAttribution>| {
        attributions
            .iter()
            .map(|attribution| matches!(attribution, PublicOplogEntryAttribution::Entity(_)))
            .collect::<Vec<_>>()
    };

    assert_eq!(
        entity(retained.attributions(owned_log, 2).await),
        vec![true, true],
        "with the full oplog, both entries belong to the entity"
    );
    retained.advance(owned_log).await;
    assert_eq!(
        entity(retained.attributions(owned_log, 2).await),
        vec![false, false],
        "the entity `Start` is below the retained start: the page reads, with the agent attribution"
    );
}

/// The public `Log` names the invocation that wrote it: the `AgentInvocationStarted` that the raw
/// entry records as its writer, or that the parents of its entity `Start` reach. Work of the
/// executor names no invocation. A page read and the enrichment of a guest resolve the same IDs,
/// also for anchors outside the entries that they read.
#[test]
async fn a_public_log_names_the_invocation_that_its_writer_anchor_reaches() {
    let retained = RetainedAttribution::new().await;
    retained.oplog.add(log_entry(1)).await.unwrap();
    let caller = crate::test_callers::sample_caller();
    let [method, tool, processing, snapshot] = add_invocation_entries(
        &retained.oplog,
        invocation_payloads_with_caller(&retained.owned_agent_id, &caller),
    )
    .await[..] else {
        panic!("one started entry for each payload")
    };
    let entity = retained.add_entity_start(Some(tool)).await;
    let nested = retained.add_entity_start(Some(entity)).await;
    let line = |message: &str, parent_start_index, invocation| OplogEntry::Log {
        timestamp: Timestamp::now_utc(),
        parent_start_index,
        invocation,
        level: LogLevel::Stdout,
        context: String::new(),
        message: message.to_string(),
        trace_context: None,
    };
    let lines = vec![
        line("method", None, Some(method)),
        line("tool", None, Some(tool)),
        line("processing", None, Some(processing)),
        line("snapshot", None, Some(snapshot)),
        line("nested entity", Some(nested), None),
        line("outside any invocation", None, None),
    ];
    let mut entries = Vec::new();
    for entry in lines {
        let index = retained.oplog.add(entry.clone()).await.unwrap();
        entries.push((
            index.as_u64(),
            golem_common::model::oplog::OplogEnrichmentEntry::Other(entry),
        ));
    }
    retained.oplog.commit(CommitLevel::Always).await.unwrap();
    let first_line = OplogIndex::from_u64(entries[0].0);
    let invocation = |ordinal: u128| -> Option<golem_common::model::InvocationId> {
        Some(Uuid::from_u128(0x100 + ordinal).into())
    };
    let expected = vec![
        ("method".to_string(), invocation(0)),
        ("tool".to_string(), invocation(1)),
        ("processing".to_string(), None),
        ("snapshot".to_string(), None),
        ("nested entity".to_string(), invocation(1)),
        ("outside any invocation".to_string(), None),
    ];
    let page_lines = |chunk: Vec<PublicOplogEntryWithIndex>| {
        chunk
            .into_iter()
            .map(|entry| match entry.entry {
                PublicOplogEntry::Log(log) => (log.message, log.invocation_id),
                other => panic!("expected a log entry, got {other:?}"),
            })
            .collect::<Vec<_>>()
    };
    let count = expected.len();
    let read = move |retained: &RetainedAttribution| {
        let oplog_service = retained.oplog_service.clone();
        let owned_agent_id = retained.owned_agent_id.clone();
        async move {
            let retention = oplog_service
                .retention(&owned_agent_id, AgentMode::Durable)
                .await
                .unwrap();
            get_public_oplog_chunk(
                Arc::new(PanicComponentService),
                oplog_service,
                &owned_agent_id,
                AgentMode::Durable,
                retention,
                test_component_id(),
                OwnerKind::ComponentAgent,
                None,
                ComponentRevision::INITIAL,
                first_line,
                count,
                ClaimVisibility::Hidden,
            )
            .await
            .unwrap()
            .entries
        }
    };

    assert_eq!(page_lines(read(&retained).await), expected, "page read");

    let mut access = RecordingOwnerStarts::default();
    let enriched = enrichment_owners(
        retained.oplog_service.clone(),
        &retained.owned_agent_id,
        AgentMode::Durable,
        &entries,
        &mut access,
    )
    .await
    .unwrap()
    .into_iter()
    .map(|owner| owner.log_invocation_id)
    .collect::<Vec<_>>();
    assert_eq!(
        enriched,
        expected.iter().map(|(_, id)| *id).collect::<Vec<_>>(),
        "enrichment"
    );
    assert!(
        [method, tool, processing, snapshot, entity, nested]
            .iter()
            .all(|anchor| access.checked.contains(anchor)),
        "the enrichment reads each anchor outside its entries only after the access check: {:?}",
        access.checked
    );

    // The retention never cuts an invocation. A writer anchor below the retained start names no
    // invocation, as an entity parent `Start` below it gives the agent attribution.
    retained.advance(processing).await;
    let mut cut = expected;
    cut[0].1 = None;
    cut[1].1 = None;
    cut[4].1 = None;
    assert_eq!(
        page_lines(read(&retained).await),
        cut,
        "anchors below the retained start"
    );
}

/// A remote range read of a `Log` line names the invocation that wrote it, also when the line's
/// `AgentInvocationStarted` is below the range: the public form of an entry includes its writer,
/// as it includes its entity attribution. The lookup of the writer is not part of the range, so
/// the entry count of the read charges only the line. The time of the lookup is part of the time
/// that the read charges.
#[test]
async fn a_range_read_of_a_line_names_its_writer_below_the_range_and_charges_only_the_range() {
    let retained = RetainedAttribution::new().await;
    retained.oplog.add(log_entry(1)).await.unwrap();
    let caller = crate::test_callers::sample_caller();
    let payloads = invocation_payloads_with_caller(&retained.owned_agent_id, &caller);
    let [method] =
        add_invocation_entries(&retained.oplog, payloads.into_iter().take(1).collect()).await[..]
    else {
        panic!("one started entry for the method")
    };
    retained.oplog.add(log_entry(1)).await.unwrap();
    let line = retained
        .oplog
        .add(OplogEntry::Log {
            timestamp: Timestamp::now_utc(),
            parent_start_index: None,
            invocation: Some(method),
            level: LogLevel::Stdout,
            context: String::new(),
            message: "method".to_string(),
            trace_context: None,
        })
        .await
        .unwrap();
    retained.oplog.commit(CommitLevel::Always).await.unwrap();
    let retention = retained
        .oplog_service
        .retention(&retained.owned_agent_id, AgentMode::Durable)
        .await
        .unwrap();
    // A cursor at the line holds the revision, so the read reads no entry before the range.
    let cursor = OplogCursor {
        next_oplog_index: line.as_u64(),
        current_component_revision: ComponentRevision::INITIAL.into(),
        query_hash: OplogCursor::query_hash(test_fingerprint(), None),
    };

    let page = get_public_oplog_range_page(
        Arc::new(PanicComponentService),
        retained.oplog_service.clone(),
        &retained.owned_agent_id,
        AgentMode::Durable,
        retention,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        test_fingerprint(),
        Some(cursor),
        Some(line),
        line,
        PublicOplogPageLimits {
            count: 10,
            max_bytes: 1_000_000,
            max_entry_bytes: 1_000_000,
        },
        OplogScanAllowance {
            entries: 1,
            millis: 600_000,
        },
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();

    let entries = public_page_entries(&page.entries);
    let [PublicOplogPageEntry::Included(entry)] = &entries[..] else {
        panic!("expected the line alone, got {entries:?}");
    };
    assert_eq!(entry.oplog_index, line);
    let PublicOplogEntry::Log(log) = &entry.entry else {
        panic!("expected a log entry, got {entry:?}");
    };
    assert!(method < line);
    assert_eq!(
        log.invocation_id,
        Some(Uuid::from_u128(0x100).into()),
        "the line names the invocation of its `AgentInvocationStarted` below the range"
    );
    assert_eq!(
        (page.scan.charged_entries, page.scan.exhausted, page.next),
        (1, false, None),
        "the read charges only the line of the range, and completes within an allowance of one"
    );
    assert!(
        page.scan.charged_millis >= 1,
        "the read charges its time, which includes the lookup of the writer"
    );
}

/// An entity `Start` at or after the retained start whose ancestor is below the start keeps its
/// entity attribution, without the ancestors below the start.
#[test]
async fn an_entity_whose_ancestor_is_below_the_retained_start_keeps_its_attribution_without_it() {
    let retained = RetainedAttribution::new().await;
    retained
        .oplog
        .add(create_entry_with_revision(
            &retained.owned_agent_id,
            ComponentRevision::INITIAL,
            None,
        ))
        .await
        .unwrap();
    let ancestor = retained.add_entity_start(None).await;
    let child = retained.add_entity_start(Some(ancestor)).await;
    let owned_log = retained
        .oplog
        .add(OplogEntry::Log {
            timestamp: Timestamp::now_utc(),
            invocation: None,
            parent_start_index: Some(child),
            level: LogLevel::Stdout,
            context: "context".to_string(),
            message: "owned by the child entity".to_string(),
            trace_context: None,
        })
        .await
        .unwrap();
    retained.oplog.commit(CommitLevel::Always).await.unwrap();
    let contexts = |attributions: Vec<PublicOplogEntryAttribution>| {
        attributions
            .into_iter()
            .map(|attribution| match attribution {
                PublicOplogEntryAttribution::Entity(context) => context,
                other => panic!("expected an entity attribution, got {other:?}"),
            })
            .collect::<Vec<_>>()
    };

    let full = contexts(retained.attributions(child, 2).await);
    assert_eq!(
        full.iter()
            .map(|context| context.ancestors.len())
            .collect::<Vec<_>>(),
        vec![1, 1],
        "with the full oplog, the ancestor entity is in the context"
    );
    retained.advance(child).await;
    let cut = contexts(retained.attributions(child, 2).await);
    assert_eq!(
        cut.iter()
            .map(|context| context.ancestors.len())
            .collect::<Vec<_>>(),
        vec![0, 0],
        "the ancestor below the start is cut"
    );
    assert_eq!(
        cut.iter()
            .map(|context| context.invocation.clone())
            .collect::<Vec<_>>(),
        full.iter()
            .map(|context| context.invocation.clone())
            .collect::<Vec<_>>(),
        "the entity of the entries stays the same"
    );
    assert_eq!(owned_log, child.next());
}

/// The `Create` entry of the agent of `owned_agent_id`, with `component_revision` as the revision
/// that the agent starts with.
fn create_entry_with_revision(
    owned_agent_id: &OwnedAgentId,
    component_revision: ComponentRevision,
    agent_type_name: Option<AgentTypeName>,
) -> OplogEntry {
    OplogEntry::create(Box::new(golem_common::model::oplog::CreateParameters {
        agent_id: owned_agent_id.agent_id,
        component_id: Some(test_component_id()),
        agent_type_name,
        canonical_key: None,
        owner_kind: OwnerKind::ComponentAgent,
        agent_mode: AgentMode::Durable,
        component_revision,
        env: Vec::new(),
        environment_id: owned_agent_id.environment_id,
        created_by: AccountId::new(),
        parent: None,
        component_size: 100,
        initial_total_linear_memory_size: 100,
        initial_active_plugins: HashSet::new(),
        local_agent_config: Vec::new(),
        constructor_parameters: None,
        standalone_tool: None,
        never_live: false,
        instance_id: Uuid::new_v4(),
        create_request: golem_common::model::oplog::CreateRequest::new(
            golem_common::model::oplog::CreateRequestKind::GetOrCreate,
            None,
            golem_common::model::caller::Caller::anonymous(),
            &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
        ),
    }))
}

#[test]
async fn public_reads_seed_conversion_from_the_revision_before_the_retained_start() {
    use golem_common::base_model::component_metadata::AgentTypeProvisionConfig;
    use golem_common::model::component::{
        AgentTypeInitialPermissions, PluginInstallationId, PluginPriority,
    };
    use golem_common::model::plugin_registration::PluginRegistrationId;

    let retained = RetainedAttribution::new().await;
    let agent_type = AgentTypeName("RevisionSensitive".to_string());
    let created_revision = ComponentRevision::new(3).unwrap();
    let expired_revision = ComponentRevision::new(8).unwrap();
    let later_revision = ComponentRevision::new(5).unwrap();
    let mut component = metadata_component(&retained.owned_agent_id);
    component.revision = expired_revision;
    let installation_id = PluginInstallationId::new();
    component.metadata = component.metadata.with_provision_configs(BTreeMap::from([(
        agent_type.clone(),
        AgentTypeProvisionConfig {
            initial_permissions: AgentTypeInitialPermissions::default().to_polymorphic_card(),
            env: BTreeMap::new(),
            config: Vec::new(),
            plugins: vec![InstalledPlugin {
                installation_id,
                installation_name: "historical-installation".to_string(),
                environment_plugin_grant_id: Default::default(),
                priority: PluginPriority(7),
                parameters: BTreeMap::new(),
                plugin_registration_id: Some(PluginRegistrationId::new()),
                plugin_name: "historical-plugin".to_string(),
                plugin_version: "1.0".to_string(),
                oplog_processor_component_id: None,
                oplog_processor_component_revision: None,
                installed_by: component.account_id,
            }],
            files: Vec::new(),
        },
    )]));
    let update = |target_revision| OplogEntry::SuccessfulUpdate {
        timestamp: Timestamp::now_utc(),
        target_revision,
        new_component_size: 100,
        new_total_linear_memory_size: None,
        new_active_plugins: HashSet::new(),
        snapshot_assisted_details: None,
        bootstrap: None,
    };
    retained
        .oplog
        .add(create_entry_with_revision(
            &retained.owned_agent_id,
            created_revision,
            Some(agent_type.clone()),
        ))
        .await
        .unwrap();
    for entry in [
        log_entry(2),
        update(expired_revision),
        OplogEntry::ActivatePlugin {
            requester: Box::new(golem_common::model::caller::Caller::anonymous()),
            timestamp: Timestamp::now_utc(),
            installation_id,
        },
        update(later_revision),
        log_entry(6),
    ] {
        retained.oplog.add(entry).await.unwrap();
    }
    retained.oplog.commit(CommitLevel::Always).await.unwrap();
    let retained_start = OplogIndex::from_u64(4);
    let page_start = |retention, from: Option<u64>| {
        oplog_page_start(
            retained.oplog_service.clone(),
            &retained.owned_agent_id,
            AgentMode::Durable,
            retention,
            None,
            from.map(OplogIndex::from_u64),
        )
    };
    assert_eq!(
        page_start(OplogRetention::FULL, Some(2)).await,
        Ok((OplogIndex::from_u64(2), created_revision))
    );
    assert_eq!(
        page_start(OplogRetention::FULL, Some(4)).await,
        Ok((retained_start, expired_revision))
    );
    retained.advance(retained_start).await;
    let retention = retained
        .oplog_service
        .retention(&retained.owned_agent_id, AgentMode::Durable)
        .await
        .unwrap();

    assert_eq!(
        page_start(retention, None).await,
        Ok((retained_start, expired_revision))
    );
    assert_eq!(
        page_start(retention, Some(6)).await,
        Ok((OplogIndex::from_u64(6), later_revision))
    );

    let range = get_public_oplog_range_page(
        Arc::new(ExactRevisionComponentService(component)),
        retained.oplog_service.clone(),
        &retained.owned_agent_id,
        AgentMode::Durable,
        retention,
        test_component_id(),
        OwnerKind::ComponentAgent,
        Some(&agent_type),
        test_fingerprint(),
        None,
        None,
        retained_start,
        PublicOplogPageLimits {
            count: 1,
            max_bytes: 4096,
            max_entry_bytes: 4096,
        },
        OplogScanAllowance {
            entries: 1,
            millis: 600_000,
        },
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();
    let entries = public_page_entries(&range.entries);
    let [PublicOplogPageEntry::Included(entry)] = &entries[..] else {
        panic!("expected one included entry, got {entries:?}");
    };
    assert_eq!(entry.oplog_index, retained_start);
    let PublicOplogEntry::ActivatePlugin(activation) = &entry.entry else {
        panic!("expected plugin activation, got {entry:?}");
    };
    assert_eq!(activation.plugin.installation_id, installation_id);
    assert_eq!(activation.plugin.plugin_name, "historical-plugin");

    // The next boundary is an update. It must not enter the seed until it is read.
    let at_update = OplogIndex::from_u64(5);
    use crate::services::oplog::retention::advance_oplog_retention;
    use crate::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };
    let faults = KeyValueStorageFaults::default();
    let storage =
        FaultInjectingKeyValueStorage::new(retained.key_value_storage.clone(), faults.clone());
    let gate = faults.pause_next("advance_retention");
    let after_update = at_update.next();
    let (advanced, at_boundary) = tokio::join!(
        advance_oplog_retention(
            &storage,
            retained.oplog_service.as_ref(),
            &retained.owned_agent_id,
            AgentMode::Durable,
            after_update,
        ),
        async {
            gate.entered().await;
            let at_boundary = advance_oplog_retention(
                retained.key_value_storage.as_ref(),
                retained.oplog_service.as_ref(),
                &retained.owned_agent_id,
                AgentMode::Durable,
                at_update,
            )
            .await;
            retained.indexed_storage.reset();
            gate.release();
            at_boundary
        },
    );
    assert_eq!(
        at_boundary.unwrap().revision_before_start(),
        expired_revision
    );
    assert_eq!(advanced.unwrap().revision_before_start(), later_revision);
    assert!(
        retained.indexed_storage.reads() > 0,
        "the retry must fold the retained suffix again"
    );
    let retention = retained
        .oplog_service
        .retention(&retained.owned_agent_id, AgentMode::Durable)
        .await
        .unwrap();
    assert_eq!(
        page_start(retention, None).await,
        Ok((after_update, later_revision))
    );
}

/// On an oplog that keeps every entry, a page from index 0 reads from index 1, and the single
/// entry read of index 0 is an invalid request, not an expired read.
#[test]
async fn a_read_from_index_0_of_a_full_oplog_starts_at_index_1() {
    use futures::{StreamExt, TryStreamExt};

    let retained = RetainedAttribution::new().await;
    futures::stream::iter(1..=3)
        .then(|index| retained.oplog.add(log_entry(index)))
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    retained.oplog.commit(CommitLevel::Always).await.unwrap();

    assert_eq!(
        oplog_page_start(
            retained.oplog_service.clone(),
            &retained.owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            None,
            Some(OplogIndex::NONE),
        )
        .await,
        Ok((OplogIndex::INITIAL, ComponentRevision::INITIAL))
    );
    let entry = get_public_oplog_entry(
        Arc::new(PanicComponentService),
        retained.oplog_service.clone(),
        &retained.owned_agent_id,
        AgentMode::Durable,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        OplogIndex::NONE,
        None,
        ClaimVisibility::Hidden,
    )
    .await;
    assert!(
        matches!(entry, Err(WorkerExecutorError::InvalidRequest { .. })),
        "{entry:?}"
    );
}

#[test]
async fn a_guest_search_validates_before_skipping_and_reads_only_revision_metadata_on_skip() {
    use futures::{StreamExt, TryStreamExt};

    let retained = RetainedAttribution::new().await;
    let revision = ComponentRevision::new(3).unwrap();
    retained
        .oplog
        .add(create_entry_with_revision(
            &retained.owned_agent_id,
            revision,
            None,
        ))
        .await
        .unwrap();
    futures::stream::iter(2..=6)
        .then(|index| retained.oplog.add(log_entry(index)))
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    retained.oplog.commit(CommitLevel::Always).await.unwrap();
    let start = OplogIndex::from_u64(5);
    retained.advance(start).await;
    retained.indexed_storage.reset();

    let search = async |query| {
        search_guest_oplog(
            Arc::new(PanicComponentService),
            retained.oplog_service.clone(),
            &retained.owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            OplogIndex::INITIAL,
            None,
            2,
            None,
            |start| scanned_revision(&retained.oplog_service, &retained.owned_agent_id, start),
            query,
            ScanBudget::default(),
            ClaimVisibility::Hidden,
            &mut UnrestrictedOwnerStarts,
        )
        .await
    };
    let invalid = "field:(";
    assert_eq!(
        search(invalid).await.err(),
        Some(CompiledQuery::parse(invalid).unwrap_err())
    );
    assert_eq!(retained.indexed_storage.reads(), 0);

    let skipped = search("context").await.unwrap();
    assert!(skipped.entries.is_empty());
    assert_eq!(skipped.next_oplog_index, start);
    assert_eq!(skipped.current_component_revision, revision);
    // Only the two tail lookups reach indexed storage, not a candidate batch.
    assert_eq!(retained.indexed_storage.reads(), 2);
}

/// A guest search whose end is before its start reads no entry, also when the entry at the start
/// matches the query.
#[test]
async fn a_guest_search_that_ends_before_its_start_reads_nothing() {
    use futures::{StreamExt, TryStreamExt};

    let retained = RetainedAttribution::new().await;
    futures::stream::iter(1..=6)
        .then(|index| retained.oplog.add(log_entry(index)))
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    retained.oplog.commit(CommitLevel::Always).await.unwrap();
    let start = OplogIndex::from_u64(5);

    let search = search_public_oplog(
        Arc::new(PanicComponentService),
        retained.oplog_service.clone(),
        &retained.owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        ComponentRevision::INITIAL,
        start,
        start,
        Some(OplogIndex::from_u64(4)),
        10,
        &CompiledQuery::parse("context").unwrap(),
        ScanBudget::default(),
        ClaimVisibility::Hidden,
        &mut UnrestrictedOwnerStarts,
    )
    .await
    .unwrap();
    assert_eq!(
        search
            .entries
            .iter()
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>(),
        Vec::<OplogIndex>::new()
    );
    assert_eq!(search.next_oplog_index, start);
}

/// The public form of a `FailedUpdate` reads the recorded `Start` at the index of its divergence
/// for the expected request. A guest batch reads that request itself only when the batch covers
/// the index of the divergence. It names a divergence outside it, so that the caller can check
/// the grant for the index before it reads the request, unless the index is below the retained
/// start. A remote reader always holds it.
#[test]
async fn a_guest_batch_names_the_divergences_outside_it_and_reads_their_requests_on_demand() {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("divergence-window").await;
    let function_name = HostFunctionName::Custom("divergent-call".to_string());
    let divergence_start = oplog
        .add(OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: None,
            function_name: function_name.clone(),
            invocation_id: None,
            observational_owner: None,
            request: Some(OplogPayload::Inline(Box::new(HostRequestNoInput {}.into()))),
            durable_function_type: DurableFunctionType::ReadLocal,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        })
        .await
        .unwrap();
    let after_start = oplog.add(log_entry(0)).await.unwrap();
    let failed_update = oplog
        .add(OplogEntry::FailedUpdate {
            timestamp: Timestamp::now_utc(),
            target_revision: ComponentRevision::new(2).unwrap(),
            details: None,
            snapshot_assisted_details: None,
            update_attempt_index: None,
            snapshot_fault: None,
            failure_class: golem_common::model::oplog::UpdateFailureClass::Divergence,
            divergence: Some(Box::new(golem_common::model::oplog::ReplayDivergence {
                oplog_index: divergence_start,
                expected: golem_common::model::oplog::ReplayStep::HostCall(
                    golem_common::model::oplog::ReplayHostCall {
                        function_name: function_name.to_string(),
                        durable_function_type: DurableFunctionType::ReadLocal.into(),
                        parent_start_index: None,
                        invocation_id: None,
                        observational_owner: None,
                        carries_request: true,
                        request: None,
                    },
                ),
                actual: golem_common::model::oplog::ReplayStep::EndOfHistory(
                    golem_schema::Empty {},
                ),
                mismatched: vec![],
                replay_start: None,
            })),
        })
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    let has_expected_request = |entry: &PublicOplogEntry| {
        let PublicOplogEntry::FailedUpdate(params) = entry else {
            panic!("expected a failed update, got {entry:?}");
        };
        let divergence = params
            .divergence
            .as_ref()
            .expect("the failed update keeps its divergence");
        assert_eq!(divergence.oplog_index, divergence_start);
        match &divergence.expected {
            golem_common::model::oplog::ReplayStep::HostCall(call) => call.request.is_some(),
            other => panic!("expected a host call, got {other:?}"),
        }
    };
    let guest_chunk = async |from: OplogIndex, count: usize| {
        get_guest_oplog_chunk(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            from,
            None,
            |_| async { Ok(ComponentRevision::INITIAL) },
            count,
            ClaimVisibility::Hidden,
            &mut UnrestrictedOwnerStarts,
        )
        .await
    };
    let failed_update_of = |entries: &[PublicOplogEntryWithIndex]| {
        entries
            .iter()
            .find(|entry| entry.oplog_index == failed_update)
            .map(|entry| entry.entry.clone())
            .expect("the batch holds the failed update")
    };

    let mut outside = guest_chunk(after_start, 2).await.unwrap();
    assert!(!has_expected_request(&failed_update_of(&outside.entries)));
    let unread = unread_expected_requests(&outside.entries, after_start, 2, OplogRetention::FULL);
    assert_eq!(unread, vec![divergence_start]);
    // A divergence below the retained start is not named, so the caller neither checks the
    // grant for it nor reads it.
    assert!(
        unread_expected_requests(
            &outside.entries,
            after_start,
            2,
            OplogRetention::at_boundary(after_start, ComponentRevision::INITIAL),
        )
        .is_empty()
    );
    read_expected_requests(
        &mut outside.entries,
        &unread,
        &(oplog_service.clone() as Arc<dyn OplogService>),
        &owned_agent_id,
        AgentMode::Durable,
    )
    .await;
    assert!(has_expected_request(&failed_update_of(&outside.entries)));
    let inside = guest_chunk(divergence_start, 3).await.unwrap();
    assert!(has_expected_request(&failed_update_of(&inside.entries)));
    assert!(
        unread_expected_requests(&inside.entries, divergence_start, 3, OplogRetention::FULL)
            .is_empty()
    );

    let search = async |from: OplogIndex, count: usize| {
        search_guest_oplog(
            Arc::new(PanicComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            from,
            None,
            count,
            None,
            |_| async { Ok(ComponentRevision::INITIAL) },
            "failed-update",
            ScanBudget::default(),
            ClaimVisibility::Hidden,
            &mut UnrestrictedOwnerStarts,
        )
        .await
    };
    let mut outside = search(after_start, 2).await.unwrap();
    assert!(!has_expected_request(&failed_update_of(&outside.entries)));
    let unread = unread_expected_requests(&outside.entries, after_start, 2, OplogRetention::FULL);
    assert_eq!(unread, vec![divergence_start]);
    read_expected_requests(
        &mut outside.entries,
        &unread,
        &(oplog_service.clone() as Arc<dyn OplogService>),
        &owned_agent_id,
        AgentMode::Durable,
    )
    .await;
    assert!(has_expected_request(&failed_update_of(&outside.entries)));
    let inside = search(divergence_start, 3).await.unwrap();
    assert!(has_expected_request(&failed_update_of(&inside.entries)));
    assert!(
        unread_expected_requests(&inside.entries, divergence_start, 3, OplogRetention::FULL)
            .is_empty()
    );

    // A search whose cursor is below the retained start scans from the retained start, but its
    // window still covers the divergence. The divergence is below the retained start, so the
    // search does not read its `Start`, although this oplog still holds it.
    let expired = search_public_oplog(
        Arc::new(PanicComponentService),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::at_boundary(after_start, ComponentRevision::INITIAL),
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        ComponentRevision::INITIAL,
        divergence_start,
        after_start,
        None,
        3,
        &CompiledQuery::parse("failed-update").unwrap(),
        ScanBudget::default(),
        ClaimVisibility::Hidden,
        &mut UnrestrictedOwnerStarts,
    )
    .await
    .unwrap();
    assert!(!has_expected_request(&failed_update_of(&expired.entries)));

    let remote = get_public_oplog_chunk(
        Arc::new(PanicComponentService),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        ComponentRevision::INITIAL,
        failed_update,
        1,
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();
    assert!(has_expected_request(&remote.entries[0].entry));
}

/// Answers the metadata of any revision, which the public form of a `SuccessfulUpdate` reads for
/// its target revision.
struct AnyRevisionComponentService;

#[async_trait]
impl ComponentService for AnyRevisionComponentService {
    async fn get(
        &self,
        _engine: &wasmtime::Engine,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
        panic!("rendering must not load executable components")
    }

    async fn get_metadata(
        &self,
        component_id: ComponentId,
        forced_revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError> {
        Ok(Component {
            id: component_id,
            revision: forced_revision.unwrap(),
            environment_id: EnvironmentId::new(),
            component_name: ComponentName("reverted".to_string()),
            hash: golem_common::model::diff::Hash::empty(),
            application_id: golem_common::model::application::ApplicationId::new(),
            account_id: AccountId::new(),
            account_email: AccountEmail::new("test@golem"),
            application_name: "test-app".parse().unwrap(),
            environment_name: "test-env".parse().unwrap(),
            component_size: 100,
            metadata: golem_common::model::component_metadata::ComponentMetadata::from_parts(
                Default::default(),
                Vec::new(),
                Vec::new(),
                BTreeMap::new(),
            ),
            created_at: jiff::Timestamp::now(),
            wasm_hash: golem_common::model::diff::Hash::empty(),
            package_metadata: None,
            object_store_key: String::new(),
        })
    }

    async fn resolve_component(
        &self,
        _component_reference: String,
        _resolving_environment: EnvironmentId,
        _resolving_application: golem_common::model::application::ApplicationId,
        _resolving_account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        panic!("rendering must use the supplied component identity")
    }

    async fn all_cached_metadata(&self) -> Vec<Component> {
        Vec::new()
    }

    async fn invalidate_all_metadata_for_environment(&self, _environment_id: EnvironmentId) {}
}

fn successful_update_entry(target_revision: ComponentRevision) -> OplogEntry {
    OplogEntry::SuccessfulUpdate {
        timestamp: Timestamp::now_utc(),
        target_revision,
        new_component_size: 100,
        new_total_linear_memory_size: None,
        new_active_plugins: HashSet::new(),
        snapshot_assisted_details: None,
        bootstrap: None,
    }
}

/// The oplog index and the decoding revision of each entry of a remote page whose entry limit
/// omits every entry.
fn omitted_revisions(
    entries: &[golem_api_grpc::proto::golem::worker::OplogPageEntry],
) -> Vec<(OplogIndex, ComponentRevision)> {
    public_page_entries(entries)
        .into_iter()
        .map(|entry| match entry {
            PublicOplogPageEntry::Omitted(omitted) => {
                (omitted.oplog_index, omitted.component_revision)
            }
            PublicOplogPageEntry::Included(entry) => {
                panic!("expected an omitted entry, got {entry:?}")
            }
        })
        .collect()
}

/// The agent runs the entries of a region that a revert later drops with the revision of the
/// update in the region, and the entries after the revert with the revision that the revert
/// restores. Every read walks the oplog in order and decodes each entry with the revision that
/// the agent ran it with: a remote page, a remote range page and a guest batch, from index 1 and
/// from a later start.
#[test]
async fn a_read_decodes_each_entry_around_a_revert_with_the_revision_that_the_agent_ran_it_with() {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("revert-deleted-update").await;
    let initial = ComponentRevision::INITIAL;
    let updated = ComponentRevision::new(5).unwrap();
    let first = oplog.add(log_entry(0)).await.unwrap();
    let update = oplog.add(successful_update_entry(updated)).await.unwrap();
    let inside = oplog.add(log_entry(0)).await.unwrap();
    let revert = oplog
        .add(OplogEntry::revert(
            OplogRegion {
                start: update,
                end: inside,
            },
            initial,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ))
        .await
        .unwrap();
    let after = oplog.add(log_entry(0)).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(
        [first, update, inside, revert, after],
        [1, 2, 3, 4, 5].map(OplogIndex::from_u64)
    );
    // The update at 2 switches the entries at 2 and 3 to the updated revision, and the revert at
    // 4 switches the entries from 4 back to the initial one.
    let ran_with = [
        (first, initial),
        (update, updated),
        (inside, updated),
        (revert, initial),
        (after, initial),
    ];

    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for start in [first, update, inside, revert, after] {
        let (page_start, page_revision) = oplog_page_start(
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            None,
            Some(start),
        )
        .await
        .unwrap();
        let page = get_public_oplog_page(
            Arc::new(AnyRevisionComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            page_revision,
            page_start,
            page_limits(1_000_000, 0),
            ClaimVisibility::Hidden,
        )
        .await
        .unwrap();
        let mut page_revisions = omitted_revisions(&page.entries);
        page_revisions.push((page.next_oplog_index, page.current_component_revision));
        observed.push(("remote page", start, page_revisions));

        let range = get_public_oplog_range_page(
            Arc::new(AnyRevisionComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            test_fingerprint(),
            None,
            Some(start),
            after,
            page_limits(1_000_000, 0),
            OplogScanAllowance {
                entries: 100,
                millis: 600_000,
            },
            ClaimVisibility::Hidden,
        )
        .await
        .unwrap();
        observed.push(("remote range", start, omitted_revisions(&range.entries)));

        // A guest batch holds the revision after its last entry for its next batch.
        let guest = get_guest_oplog_chunk(
            Arc::new(AnyRevisionComponentService),
            oplog_service.clone(),
            &owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            start,
            Some(page_revision),
            |_| async { Ok(page_revision) },
            10,
            ClaimVisibility::Hidden,
            &mut UnrestrictedOwnerStarts,
        )
        .await
        .unwrap();
        observed.push((
            "guest batch",
            start,
            vec![(guest.next_oplog_index, guest.current_component_revision)],
        ));

        let entries = ran_with
            .iter()
            .copied()
            .filter(|(index, _)| *index >= start)
            .collect::<Vec<_>>();
        let next = (after.next(), initial);
        expected.push((
            "remote page",
            start,
            entries.iter().copied().chain([next]).collect(),
        ));
        expected.push(("remote range", start, entries));
        expected.push(("guest batch", start, vec![next]));
    }
    assert_eq!(observed, expected);
}

/// A read that stops after an update holds the updated revision for its continuation: the cursor
/// of a remote page or range page, and the next batch of a guest resource. A revert that drops
/// the update arrives before the continuation, which then decodes the entry of the dropped region
/// with the updated revision and the entries after the revert with the revision that the revert
/// restores.
#[test]
async fn a_read_continued_after_a_later_revert_decodes_the_entries_after_it_with_the_restored_revision()
 {
    let (oplog_service, owned_agent_id, oplog) = open_test_oplog("revert-after-cursor").await;
    let initial = ComponentRevision::INITIAL;
    let updated = ComponentRevision::new(5).unwrap();
    oplog.add(log_entry(0)).await.unwrap();
    let update = oplog.add(successful_update_entry(updated)).await.unwrap();
    let inside = oplog.add(log_entry(0)).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    let page = get_public_oplog_page(
        Arc::new(AnyRevisionComponentService),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        initial,
        OplogIndex::INITIAL,
        PublicOplogPageLimits {
            count: 2,
            ..page_limits(1_000_000, 0)
        },
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();
    let cursor = OplogCursor {
        next_oplog_index: page.next_oplog_index.as_u64(),
        current_component_revision: page.current_component_revision.into(),
        query_hash: OplogCursor::query_hash(test_fingerprint(), None),
    };
    let guest = get_guest_oplog_chunk(
        Arc::new(AnyRevisionComponentService),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        OplogIndex::INITIAL,
        Some(initial),
        |_| async { Ok(initial) },
        2,
        ClaimVisibility::Hidden,
        &mut UnrestrictedOwnerStarts,
    )
    .await
    .unwrap();
    assert_eq!(
        [
            (page.next_oplog_index, page.current_component_revision),
            (guest.next_oplog_index, guest.current_component_revision),
        ],
        [(inside, updated); 2]
    );

    let revert = oplog
        .add(OplogEntry::revert(
            OplogRegion {
                start: update,
                end: inside,
            },
            initial,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ))
        .await
        .unwrap();
    let after = oplog.add(log_entry(0)).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    let (page_start, page_revision) = oplog_page_start(
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        Some(cursor.clone()),
        Some(OplogIndex::INITIAL),
    )
    .await
    .unwrap();
    let next_page = get_public_oplog_page(
        Arc::new(AnyRevisionComponentService),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        page_revision,
        page_start,
        page_limits(1_000_000, 0),
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();
    let mut page_revisions = omitted_revisions(&next_page.entries);
    page_revisions.push((
        next_page.next_oplog_index,
        next_page.current_component_revision,
    ));
    let next_range = get_public_oplog_range_page(
        Arc::new(AnyRevisionComponentService),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        OplogRetention::FULL,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        test_fingerprint(),
        Some(cursor),
        Some(OplogIndex::INITIAL),
        after,
        page_limits(1_000_000, 0),
        OplogScanAllowance {
            entries: 100,
            millis: 600_000,
        },
        ClaimVisibility::Hidden,
    )
    .await
    .unwrap();
    let next_guest = get_guest_oplog_chunk(
        Arc::new(AnyRevisionComponentService),
        oplog_service.clone(),
        &owned_agent_id,
        AgentMode::Durable,
        test_component_id(),
        OwnerKind::ComponentAgent,
        None,
        guest.next_oplog_index,
        Some(guest.current_component_revision),
        |_| async { Ok(guest.current_component_revision) },
        10,
        ClaimVisibility::Hidden,
        &mut UnrestrictedOwnerStarts,
    )
    .await
    .unwrap();

    assert_eq!(
        [
            ("remote page", page_revisions),
            ("remote range", omitted_revisions(&next_range.entries)),
            (
                "guest batch",
                vec![(
                    next_guest.next_oplog_index,
                    next_guest.current_component_revision
                )],
            ),
        ],
        [
            (
                "remote page",
                vec![
                    (inside, updated),
                    (revert, initial),
                    (after, initial),
                    (after.next(), initial),
                ],
            ),
            (
                "remote range",
                vec![(inside, updated), (revert, initial), (after, initial)],
            ),
            ("guest batch", vec![(after.next(), initial)]),
        ]
    );
}

/// The kinds of entry whose public form reads the entry that holds its result.
#[derive(Clone, Copy, Debug)]
enum ReferredResult {
    /// An `AgentInvocationFinished` that refers to its `AgentInvocationReturned`.
    Returned,
    /// An RPC `End` that refers to the `RemoteResult` session record of the call.
    RpcSession,
    /// A tool `End` that refers to the `RemoteResult` session record of the tool.
    ToolSession,
}

/// An oplog whose last entry is a terminal of `kind` that refers to an entry before it, with the
/// search query that matches the terminal, the index of the terminal, and the indexes outside the
/// terminal that a guest batch of the terminal alone checks and reads, in their order.
async fn referred_result_oplog(
    kind: ReferredResult,
) -> (
    Arc<PrimaryOplogService>,
    OwnedAgentId,
    OplogIndex,
    Vec<OplogIndex>,
    &'static str,
) {
    let (service, owner, oplog) = open_test_oplog("referred-result").await;
    let (terminal, reads, query) = add_referred_result(&oplog, &owner, kind).await;
    (service, owner, terminal, reads, query)
}

/// Adds a terminal of `kind` and the entries that it refers to to `oplog` of `owner`, and commits
/// them. Returns the index of the terminal, the indexes outside the terminal that a guest batch of
/// the terminal alone checks and reads, in their order, and the search query that matches the
/// terminal.
async fn add_referred_result(
    oplog: &Arc<dyn crate::services::oplog::Oplog>,
    owner: &OwnedAgentId,
    kind: ReferredResult,
) -> (OplogIndex, Vec<OplogIndex>, &'static str) {
    use golem_common::model::durable_stream::{
        DURABLE_STREAM_FORMAT_VERSION, StreamRegistrationInvocation, StreamSessionRecord,
        StreamSessionRemoteResultRecord,
    };
    use golem_common::model::oplog::payload::types::{RecordedRpcResult, RemoteResultReference};
    use golem_common::model::oplog::{
        FinishedResult, HostResponseGolemRpcInvokeAndAwait, ReturnedValue,
    };

    let value = golem_common::schema::streaming::encode_recursive_stream_value(
        &SchemaValue::String("the referred result".into()),
        |_, _| Ok(0),
    )
    .unwrap()
    .encode_to_vec();
    let (terminal, reads, query) = match kind {
        ReferredResult::Returned => {
            let invocation_id = Uuid::from_u128(0x2244).into();
            let returned = oplog
                .add(OplogEntry::AgentInvocationReturned {
                    timestamp: Timestamp::now_utc(),
                    invocation_id,
                    result: oplog
                        .upload_payload(&ReturnedValue {
                            value,
                            stream_bindings: vec![],
                        })
                        .await
                        .unwrap(),
                    method_name: None,
                    component_revision: ComponentRevision::INITIAL,
                })
                .await
                .unwrap();
            let finished = oplog
                .add(OplogEntry::AgentInvocationFinished {
                    timestamp: Timestamp::now_utc(),
                    invocation_id,
                    result: FinishedResult::Returned(returned),
                    method_name: None,
                    consumed_fuel: 0,
                    component_revision: ComponentRevision::INITIAL,
                    awaits_settlement: false,
                    tool_contract: None,
                })
                .await
                .unwrap();
            (finished, vec![returned], "agent-invocation-finished")
        }
        ReferredResult::RpcSession | ReferredResult::ToolSession => {
            let tool = matches!(kind, ReferredResult::ToolSession);
            let start = oplog
                .add(OplogEntry::Start {
                    timestamp: Timestamp::now_utc(),
                    parent_start_index: None,
                    function_name: if tool {
                        HostFunctionName::GolemEntityInvoke
                    } else {
                        HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult
                    },
                    invocation_id: None,
                    observational_owner: None,
                    request: tool.then(|| {
                        OplogPayload::Inline(Box::new(test_entity_request(
                            owner,
                            AgentEntity::Tool(ToolName::try_from("referred").unwrap()),
                            EntityCallMode::Synchronous,
                            None,
                            "input".to_string().into_typed_schema_value().unwrap(),
                            Default::default(),
                        )))
                    }),
                    durable_function_type: DurableFunctionType::WriteRemote,
                    span_started: None,
                    denial: None,
                    creation_record: None,
                    tool_contract: None,
                })
                .await
                .unwrap();
            let session_key = StreamRegistrationInvocation::Local(Uuid::from_u128(0x2245).into());
            let session = oplog
                .add(OplogEntry::StreamSession {
                    timestamp: Timestamp::now_utc(),
                    entity_parent_start_index: tool.then_some(start),
                    record: oplog
                        .upload_payload(&StreamSessionRecord::RemoteResult(
                            StreamSessionRemoteResultRecord {
                                format_version: DURABLE_STREAM_FORMAT_VERSION,
                                session_key: session_key.clone(),
                                result: value,
                                stream_mappings: vec![],
                            },
                        ))
                        .await
                        .unwrap(),
                    summary: None,
                    tool_contract: None,
                })
                .await
                .unwrap();
            let reference = RemoteResultReference {
                index: session,
                session_key,
            };
            let response: HostResponse = if tool {
                HostResponseEntityInvocation {
                    terminal: SerializableToolOperationTerminal {
                        body_execution: SerializableEntityBodyExecution::Executed,
                        result: RecordedToolResult::RemoteSuccess(reference),
                        admission_refusal: None,
                    },
                }
                .into()
            } else {
                HostResponseGolemRpcInvokeAndAwait {
                    result: RecordedRpcResult::Remote(reference),
                }
                .into()
            };
            let contract = if tool {
                let schema = SchemaGraph::anonymous(SchemaType::string());
                Some(add_tool_contract(oplog, Some(schema)).await)
            } else {
                None
            };
            let end = oplog
                .add(OplogEntry::end(
                    start,
                    Some(oplog.upload_payload(&response).await.unwrap()),
                    false,
                    None,
                    None,
                    contract,
                ))
                .await
                .unwrap();
            (end, vec![start, session], "end")
        }
    };
    oplog.commit(CommitLevel::Always).await.unwrap();
    (terminal, reads, query)
}

/// The public form of a terminal reads the entry that holds its result: the
/// `AgentInvocationReturned` of an `AgentInvocationFinished`, or the `RemoteResult` session record
/// of an RPC or a tool `End`. A guest batch whose grant check does not cover that entry reads it
/// only after its access allows it, and fails without reading it when the access refuses it. The
/// attribution of the `End` checks the `Start` of the call first. The public form of an RPC `End`
/// reads that `Start` too, and checks it again, because the attribution reads the retention
/// separately. The contract of a tool `End` holds only the schema of its result, so the batch reads
/// it without a check. With an access that allows every entry, the batch gives the same entry as a
/// remote read.
#[test]
async fn a_guest_batch_reads_a_referred_result_outside_it_only_after_its_access_allows_it() {
    for kind in [
        ReferredResult::Returned,
        ReferredResult::RpcSession,
        ReferredResult::ToolSession,
    ] {
        let (service, owner, terminal, reads, query) = referred_result_oplog(kind).await;
        let guest_chunk = async |access: &mut RecordingOwnerStarts| {
            get_guest_oplog_chunk(
                Arc::new(PanicComponentService),
                service.clone(),
                &owner,
                AgentMode::Durable,
                test_component_id(),
                OwnerKind::ComponentAgent,
                None,
                terminal,
                Some(ComponentRevision::INITIAL),
                |_| async { Ok(ComponentRevision::INITIAL) },
                1,
                ClaimVisibility::Hidden,
                access,
            )
            .await
            .map(|chunk| chunk.entries)
        };
        let guest_search = async |access: &mut RecordingOwnerStarts| {
            search_guest_oplog(
                Arc::new(PanicComponentService),
                service.clone(),
                &owner,
                AgentMode::Durable,
                test_component_id(),
                OwnerKind::ComponentAgent,
                None,
                terminal,
                None,
                1,
                Some(ComponentRevision::INITIAL),
                |_| async { Ok(ComponentRevision::INITIAL) },
                query,
                ScanBudget::default(),
                ClaimVisibility::Hidden,
                access,
            )
            .await
            .map(|search| search.entries)
        };
        let remote = get_public_oplog_chunk(
            Arc::new(PanicComponentService),
            service.clone(),
            &owner,
            AgentMode::Durable,
            OplogRetention::FULL,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            terminal,
            1,
            ClaimVisibility::Hidden,
        )
        .await
        .unwrap()
        .entries;
        assert_eq!(remote.len(), 1, "{kind:?}");
        let checks = match kind {
            ReferredResult::RpcSession => vec![reads[0], reads[0], reads[1]],
            _ => reads.clone(),
        };

        for search in [false, true] {
            let read = async |access: &mut RecordingOwnerStarts| {
                if search {
                    guest_search(access).await
                } else {
                    guest_chunk(access).await
                }
            };
            let mut access = RecordingOwnerStarts::default();
            assert_eq!(
                read(&mut access).await.as_ref(),
                Ok(&remote),
                "{kind:?}, search {search}"
            );
            assert_eq!(access.checked, checks, "{kind:?}, search {search}");
            for index in &reads {
                let denied = checks
                    .iter()
                    .position(|checked| checked == index)
                    .expect("each read index is checked");
                let mut access = RecordingOwnerStarts::denying(*index);
                assert_eq!(
                    read(&mut access).await,
                    Err(RecordingOwnerStarts::DENIED.to_string()),
                    "{kind:?}, search {search}, denied {index}"
                );
                assert_eq!(
                    access.checked,
                    checks[..=denied],
                    "{kind:?}, search {search}: the batch reads nothing after the refused entry"
                );
            }
        }
    }
}

/// A guest batch neither checks nor reads a referred result, or the contract of a tool result,
/// below the retained start: the oplog no longer keeps it, so the batch fails as expired. This
/// holds also at index 1, which the oplog lets a reader read alone below the retained start.
#[test]
async fn a_guest_batch_checks_and_reads_no_referred_result_below_the_retained_start() {
    use golem_common::model::oplog::{FinishedResult, ReturnedValue};

    for contract in [false, true] {
        let retained = RetainedAttribution::new().await;
        let invocation_id = Uuid::from_u128(0x2246).into();
        let (referred, result) = if contract {
            let referred = add_tool_contract(
                &retained.oplog,
                Some(SchemaGraph::anonymous(SchemaType::string())),
            )
            .await;
            let result = golem_common::model::RecordedInvocationResult::ExternalTool(Ok(Some(
                SchemaValue::String("tool result".into()),
            )));
            (
                referred,
                FinishedResult::Payload(OplogPayload::Inline(Box::new(result))),
            )
        } else {
            let returned = retained
                .oplog
                .add(OplogEntry::AgentInvocationReturned {
                    timestamp: Timestamp::now_utc(),
                    invocation_id,
                    result: retained
                        .oplog
                        .upload_payload(&ReturnedValue {
                            value: vec![],
                            stream_bindings: vec![],
                        })
                        .await
                        .unwrap(),
                    method_name: None,
                    component_revision: ComponentRevision::INITIAL,
                })
                .await
                .unwrap();
            (returned, FinishedResult::Returned(returned))
        };
        let finished = retained
            .oplog
            .add(OplogEntry::AgentInvocationFinished {
                timestamp: Timestamp::now_utc(),
                invocation_id,
                result,
                method_name: None,
                consumed_fuel: 0,
                component_revision: ComponentRevision::INITIAL,
                awaits_settlement: false,
                tool_contract: contract.then_some(referred),
            })
            .await
            .unwrap();
        assert_eq!(referred, OplogIndex::INITIAL);
        retained.oplog.commit(CommitLevel::Always).await.unwrap();
        retained.advance(finished).await;

        let mut access = RecordingOwnerStarts::default();
        let error = get_guest_oplog_chunk(
            Arc::new(PanicComponentService),
            retained.oplog_service.clone(),
            &retained.owned_agent_id,
            AgentMode::Durable,
            test_component_id(),
            OwnerKind::ComponentAgent,
            None,
            finished,
            Some(ComponentRevision::INITIAL),
            |_| async { Ok(ComponentRevision::INITIAL) },
            1,
            ClaimVisibility::Hidden,
            &mut access,
        )
        .await
        .err()
        .expect("the referred result is expired");
        assert!(
            error.contains(&format!("expired: it starts at index {finished}")),
            "{error}"
        );
        assert_eq!(access.checked, vec![]);
    }
}

/// The public form of an RPC `End` reads the `Start` of the call. The attribution of the `End`
/// reads no `Start` below the retained start, so a guest batch does not read it either, also at
/// index 1, which the oplog lets a reader read alone: the batch fails as expired, and checks no
/// index.
#[test]
async fn a_guest_batch_reads_no_rpc_start_below_the_retained_start() {
    let retained = RetainedAttribution::new().await;
    let (end, reads, query) = add_referred_result(
        &retained.oplog,
        &retained.owned_agent_id,
        ReferredResult::RpcSession,
    )
    .await;
    let [start, session] = reads[..] else {
        panic!("an RPC `End` reads its `Start` and its session record: {reads:?}");
    };
    assert_eq!(start, OplogIndex::INITIAL);
    retained.advance(session).await;

    for search in [false, true] {
        let mut access = RecordingOwnerStarts::default();
        let error = if search {
            search_guest_oplog(
                Arc::new(PanicComponentService),
                retained.oplog_service.clone(),
                &retained.owned_agent_id,
                AgentMode::Durable,
                test_component_id(),
                OwnerKind::ComponentAgent,
                None,
                end,
                None,
                1,
                Some(ComponentRevision::INITIAL),
                |_| async { Ok(ComponentRevision::INITIAL) },
                query,
                ScanBudget::default(),
                ClaimVisibility::Hidden,
                &mut access,
            )
            .await
            .map(|search| search.entries)
        } else {
            get_guest_oplog_chunk(
                Arc::new(PanicComponentService),
                retained.oplog_service.clone(),
                &retained.owned_agent_id,
                AgentMode::Durable,
                test_component_id(),
                OwnerKind::ComponentAgent,
                None,
                end,
                Some(ComponentRevision::INITIAL),
                |_| async { Ok(ComponentRevision::INITIAL) },
                1,
                ClaimVisibility::Hidden,
                &mut access,
            )
            .await
            .map(|chunk| chunk.entries)
        }
        .expect_err("the `Start` of the call is expired");
        assert!(
            error.contains(&format!("expired: it starts at index {session}")),
            "search {search}: {error}"
        );
        assert_eq!(access.checked, vec![], "search {search}");
    }
}
