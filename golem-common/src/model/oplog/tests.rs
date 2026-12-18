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

use crate::base_model::caller::test_support::{
    every_principal, original_claims_json, sample_caller, user_principal,
};
use crate::base_model::caller::{
    Caller, ClaimVisibility, Claims, Pair, Principal, PublicCaller, PublicClaims, PublicPrincipal,
    PublicUserPrincipal, UserPrincipal,
};
use crate::base_model::component::PluginInstallationId;
use crate::base_model::webhook::{
    PendingInvocationRemovalReason, WebhookHeader, WebhookKind, WebhookOptions, WebhookRequest,
};
use crate::model::card::{
    AccountCardHolder, AgentCardHolder, ApplicationCardHolder, Card, CardHolder, CardId,
    InvocationWalletPin, PublicInvocationWalletPin, StoredCard, WalletVersionToken,
};
use crate::model::component::ComponentRevision;
use crate::model::component::PluginPriority;
use crate::model::environment::EnvironmentId;
use crate::model::invocation_context::{SpanId, TraceId};
use crate::model::lucene::{CompiledQuery, Query};
use crate::model::oplog::host_functions::HostFunctionName;
use crate::model::oplog::payload::types::{SecretRevealAudit, SerializableDateTime};
use crate::model::oplog::payload::{HostRequestSecretReveal, HostResponseSecretRevealed};
use crate::model::oplog::public_oplog_entry::{
    ActivatePluginParams, AgentInvocationFailedParams, AgentInvocationFinishedParams,
    AgentInvocationSettledParams, AgentInvocationStartedParams, BeginRemoteTransactionParams,
    CancelPendingInvocationParams, CancelledParams, CardDerivedParams, CardExpiredParams,
    CardInstalledParams, CardRevokedCascadeParams, CardRevokedParams, CardTransferConfirmedParams,
    CardTransferStartedParams, CardTransferredParams, CommittedRemoteTransactionParams,
    CreateParams, CreateResourceParams, DeactivatePluginParams, DropResourceParams, EndParams,
    ErrorParams, ExitedParams, FailedUpdateParams, FilesystemOrderingPointParams, GrowMemoryParams,
    InterruptedParams, InvocationCancelDeliveredParams, InvocationCancelRequestedParams, LogParams,
    PendingAgentInvocationParams, PendingUpdateParams, PreCommitRemoteTransactionParams,
    PreRollbackRemoteTransactionParams, PromiseCompletedParams, PromiseCreatedParams,
    RemoveRetryPolicyParams, RestartParams, ResumeRequestedParams, ResumedParams, RevertParams,
    RolledBackRemoteTransactionParams, RpcWaiterRegisteredParams, RpcWaitersWokenParams,
    SetRetryPolicyParams, SimulatedCrashParams, SnapshotConfirmedParams, SnapshotParams,
    SpanClosedParams, StartParams, SuccessfulUpdateParams, SuspendParams, WebhookClosedParams,
    WebhookCreatedParams, WebhookGateParams,
};
use crate::model::oplog::{
    AgentInitializationParameters, AgentInvocationOutputParameters,
    AgentMethodInvocationParameters, AgentResourceId, DurableFunctionType, DurableInvocationId,
    FilesystemSnapshotName, FinishedResult, JsonSnapshotData, LogLevel, MultipartPartData,
    MultipartSnapshotData, MultipartSnapshotPart, OmittedOplogEntry, OplogEntry, OplogErrorKind,
    OplogPayload, PayloadId, PluginInstallationDescription, PublicAgentEntity,
    PublicAgentEntityKind, PublicAgentInvocation, PublicAgentInvocationResult, PublicAttribute,
    PublicAttributeValue, PublicDurableFunctionType, PublicEntityCallMode, PublicEntityInvocation,
    PublicEntityInvocationContext, PublicEntityInvocationOperation,
    PublicFailedSnapshotAssistedUpdateDetails, PublicLocalSpanData, PublicOplogEntry,
    PublicOplogEntryAttribution, PublicOplogEntryWithIndex, PublicOplogPageEntry,
    PublicQueuedCardEvent, PublicSnapshotAssistedUpdateDetails, PublicSnapshotData,
    PublicSpanAttributes, PublicSpanData, PublicSpanFinished, PublicSpanKind, PublicSpanLink,
    PublicSpanOutcome, PublicSpanStarted, PublicToolInvocationOperation,
    PublicTypedAgentConfigEntry, PublicUpdateDescription, QueuedCardEvent, RawSnapshotData,
    SaveSnapshotParameters, SnapshotBasedUpdateParameters, StringAttributeValue,
    ToolResultContract, UpdateDescription, UpdateFailureClass,
};
use crate::model::regions::OplogRegion;
use crate::model::{
    AccountId, AgentFingerprint, AgentId, AgentInvocationPayload, ComponentId, IdempotencyKey,
    InvocationId, OplogIndex, StoredAgentInvocationPayload, Timestamp, TransactionId,
};
use crate::schema::IntoTypedSchemaValue;
use crate::schema::graph::{SchemaGraph, TypedSchemaValue};
use crate::schema::schema_type::{NamedFieldType, ResultSpec, SchemaType, VariantCaseType};
use crate::schema::schema_value::{ResultValuePayload, SchemaValue, VariantValuePayload};
use golem_schema::Empty;
use poem_openapi::types::ToJSON;
use pretty_assertions::assert_eq;
use std::collections::{BTreeMap, BTreeSet};
use test_r::test;
use uuid::Uuid;

#[cfg(target_pointer_width = "64")]
#[test]
fn raw_oplog_entry_fits_in_192_bytes() {
    assert!(std::mem::size_of::<OplogEntry>() <= 192);
}

#[test]
fn durable_invocation_id_uses_variable_length_integers() {
    for (anchor, ordinal, size) in [
        (0, 0, 2),
        (127, 127, 2),
        (128, 0, 3),
        (300_000, 129, 5),
        (u64::MAX, u64::MAX, 20),
    ] {
        let id = DurableInvocationId::new(OplogIndex::from_u64(anchor), ordinal);
        let bytes = crate::serialization::serialize(&id).unwrap();
        assert_eq!(bytes.len() - 1, size, "{id}");
        let decoded: DurableInvocationId = crate::serialization::deserialize(&bytes).unwrap();
        assert_eq!(decoded, id);
    }
}

#[test]
fn durable_function_type_contract() {
    use golem_api_grpc::proto::golem::worker::{WrappedFunctionType, raw_oplog_entry};

    for (function_type, name, tag) in [
        (DurableFunctionType::ReadLocal, "ReadLocal", 0),
        (DurableFunctionType::WriteLocal, "WriteLocal", 1),
        (DurableFunctionType::ReadRemote, "ReadRemote", 2),
        (DurableFunctionType::WriteRemote, "WriteRemote", 3),
    ] {
        let public = PublicDurableFunctionType::from(function_type.clone());
        let json = serde_json::json!({ "type": name });
        assert_eq!(serde_json::to_value(&public).unwrap(), json);
        assert_eq!(
            serde_json::from_value::<PublicDurableFunctionType>(json).unwrap(),
            public
        );
        let proto: WrappedFunctionType = public.clone().into();
        assert_eq!(proto.r#type, tag);
        assert_eq!(PublicDurableFunctionType::try_from(proto).unwrap(), public);

        let entry = OplogEntry::Start {
            timestamp: Timestamp::now_utc().rounded(),
            parent_start_index: Some(OplogIndex::from_u64(7)),
            function_name: HostFunctionName::Custom("operation".to_string()),
            invocation_id: None,
            observational_owner: None,
            request: None,
            durable_function_type: function_type,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        };
        let bytes = crate::serialization::serialize(&entry).unwrap();
        assert_eq!(
            crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap(),
            entry
        );
        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            entry.clone().try_into().unwrap();
        assert_eq!(OplogEntry::try_from(proto.clone()).unwrap(), entry);
        for invalid_tag in [4, 5, -1, 99] {
            assert!(
                PublicDurableFunctionType::try_from(WrappedFunctionType {
                    r#type: invalid_tag,
                })
                .is_err()
            );
            let mut invalid = proto.clone();
            let Some(raw_oplog_entry::Entry::Start(start)) = &mut invalid.entry else {
                panic!("expected Start");
            };
            start.durable_function_type = Some(WrappedFunctionType {
                r#type: invalid_tag,
            });
            assert!(OplogEntry::try_from(invalid).is_err());
        }
    }
    for removed in ["WriteRemoteBatched", "WriteRemoteTransaction"] {
        assert!(
            serde_json::from_value::<PublicDurableFunctionType>(
                serde_json::json!({ "type": removed, "index": 7 }),
            )
            .is_err()
        );
    }
}

#[test]
fn start_desert_roundtrip() {
    use crate::model::invocation_context::AttributeValue;
    use crate::model::oplog::raw_types::{AttributeMap, SpanKind, SpanStarted};

    let entry = OplogEntry::Start {
        timestamp: Timestamp::now_utc().rounded(),
        parent_start_index: Some(OplogIndex::from_u64(7)),
        function_name: HostFunctionName::Custom("operation".to_string()),
        invocation_id: Some(DurableInvocationId::new(OplogIndex::from_u64(300_000), 129)),
        observational_owner: Some(OplogIndex::from_u64(6)),
        request: None,
        durable_function_type: DurableFunctionType::WriteRemote,
        span_started: Some(Box::new(SpanStarted {
            span_id: SpanId::generate(),
            trace_id: TraceId::generate(),
            trace_states: vec!["origin=one".into()],
            parent_span_id: Some(SpanId::generate()),
            links: vec![],
            started_at: Timestamp::now_utc().rounded(),
            attributes: AttributeMap(BTreeMap::from([(
                "name".into(),
                AttributeValue::String("operation".into()),
            )])),
            kind: SpanKind::Client,
        })),
        denial: None,
        creation_record: None,
        tool_contract: None,
    };

    let bytes = crate::serialization::serialize(&entry).unwrap();
    let decoded: OplogEntry = crate::serialization::deserialize(&bytes).unwrap();
    assert_eq!(decoded, entry);
}

#[test]
fn end_and_cancelled_desert_roundtrip_with_spans() {
    use crate::model::invocation_context::AttributeValue;
    use crate::model::oplog::raw_types::{AttributeMap, SpanAttributes, SpanFinished, SpanOutcome};

    let span_id = SpanId::generate();
    let entries = [
        OplogEntry::End {
            timestamp: Timestamp::now_utc().rounded(),
            start_index: OplogIndex::from_u64(7),
            response: None,
            forced_commit: false,
            span_finished: Some(SpanFinished {
                span_id: span_id.clone(),
                finished_at: Timestamp::now_utc().rounded(),
                outcome: SpanOutcome::Completed,
            }),
            span_attributes: Some(SpanAttributes {
                span_id: span_id.clone(),
                attributes: AttributeMap(BTreeMap::from([(
                    "result".into(),
                    AttributeValue::String("ok".into()),
                )])),
            }),
            tool_contract: None,
        },
        OplogEntry::Cancelled {
            timestamp: Timestamp::now_utc().rounded(),
            start_index: OplogIndex::from_u64(8),
            partial: None,
            awaited_rpc_binding: Some(OplogIndex::from_u64(9)),
            span_finished: Some(SpanFinished {
                span_id,
                finished_at: Timestamp::now_utc().rounded(),
                outcome: SpanOutcome::Cancelled,
            }),
        },
    ];

    for entry in entries {
        let bytes = crate::serialization::serialize(&entry).unwrap();
        let decoded: OplogEntry = crate::serialization::deserialize(&bytes).unwrap();
        assert_eq!(decoded, entry);
    }
}

#[test]
fn log_trace_context_binary_and_raw_protobuf_roundtrip() {
    use crate::model::oplog::LogTraceContext;

    let entry = OplogEntry::Log {
        timestamp: Timestamp::now_utc().rounded(),
        invocation: Some(OplogIndex::from_u64(5)),
        parent_start_index: Some(OplogIndex::from_u64(7)),
        level: LogLevel::Info,
        context: "request".to_string(),
        message: "handled".to_string(),
        trace_context: Some(LogTraceContext {
            trace_id: TraceId::from_string("00112233445566778899aabbccddeeff").unwrap(),
            span_id: SpanId::from_string("0123456789abcdef").unwrap(),
        }),
    };

    let bytes = crate::serialization::serialize(&entry).unwrap();
    let decoded: OplogEntry = crate::serialization::deserialize(&bytes).unwrap();
    assert_eq!(decoded, entry);

    let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
        entry.clone().try_into().unwrap();
    assert_eq!(OplogEntry::try_from(proto).unwrap(), entry);
}

#[test]
fn durable_stream_summaries_binary_and_raw_protobuf_roundtrip_without_cached_payloads() {
    use crate::model::durable_stream::{
        LocalStreamId, StreamItemsPayload, StreamItemsRecord, StreamOffset,
        StreamRegistrationInvocation, StreamSessionFinishedRecord, StreamSessionRecord,
        StreamSessionRemoteResultRecord, StreamTerminal, StreamTerminalAuthor,
        StreamTerminalOrigin, StreamTerminalRecord,
    };
    use crate::model::oplog::PayloadId;
    use crate::model::oplog::raw_types::{
        DurableStreamEventSummary, DurableStreamOutcome, DurableStreamTerminalOutcome,
    };

    let stream_id = LocalStreamId(OplogIndex::from_u64(4));
    let items = StreamItemsRecord {
        format_version: 1,
        stream_id,
        first_sequence: 0,
        nested_stream_ids: vec![],
        newly_registered_stream_ids: vec![],
        payload: StreamItemsPayload::Values(vec![vec![1], vec![2], vec![3]]),
        offsets: vec![],
    };
    let successful_end = StreamTerminalRecord {
        format_version: 1,
        stream_id,
        sequence: 3,
        offset: StreamOffset::new(OplogIndex::from_u64(5), 0),
        authored_by: StreamTerminalAuthor::Guest,
        origin: StreamTerminalOrigin::Source,
        terminal: StreamTerminal::Finished,
    };
    let failed_end = StreamTerminalRecord {
        terminal: StreamTerminal::Failed(crate::model::durable_stream::StreamError::Trapped(
            "trap".into(),
        )),
        ..successful_end.clone()
    };
    let session_key = StreamRegistrationInvocation::Local(
        Uuid::from_u128(0x0123456789abcdef_fedcba9876543210).into(),
    );
    let successful_session = StreamSessionRecord::Finished(StreamSessionFinishedRecord {
        format_version: 1,
        session_key: session_key.clone(),
        result: Ok(()),
    });
    let failed_session = StreamSessionRecord::Finished(StreamSessionFinishedRecord {
        format_version: 1,
        session_key: session_key.clone(),
        result: Err(crate::model::durable_stream::SessionFailure::Invocation),
    });
    let session_result = StreamSessionRecord::RemoteResult(StreamSessionRemoteResultRecord {
        format_version: 1,
        session_key: session_key.clone(),
        result: vec![7],
        stream_mappings: vec![],
    });
    let session_cancellation = StreamSessionRecord::CancelRequested(
        crate::model::durable_stream::StreamSessionCancelRequestedRecord {
            format_version: 1,
            session_key: session_key.clone(),
        },
    );
    let session_expired =
        StreamSessionRecord::Expired(crate::model::durable_stream::StreamSessionExpiredRecord {
            format_version: 1,
            route_scope: crate::model::durable_stream::durable_stream_route_scope(
                "environment",
                "1",
                "route",
            ),
            public_session_id: "public-stream".to_string(),
            session_key: *session_key.idempotency_key(),
            expected_deadline_millis: 100,
            expired_at_millis: 100,
        });
    let irrelevant_session = StreamSessionRecord::ExpiryRefreshed(
        crate::model::durable_stream::StreamSessionExpiryRefreshedRecord {
            format_version: 1,
            route_scope: crate::model::durable_stream::durable_stream_route_scope(
                "environment",
                "1",
                "route",
            ),
            public_session_id: "public-stream".to_string(),
            session_key: *session_key.idempotency_key(),
            expected_deadline_millis: 100,
            refreshed_at_millis: 50,
            deadline_millis: 200,
        },
    );
    let summaries = [
        Some(DurableStreamEventSummary::Registered),
        Some(DurableStreamEventSummary::items(&items)),
        Some(DurableStreamEventSummary::terminal(&successful_end)),
        Some(DurableStreamEventSummary::terminal(&failed_end)),
        Some(DurableStreamEventSummary::terminal(&StreamTerminalRecord {
            terminal: StreamTerminal::ConsumerCancelled { details: None },
            ..successful_end.clone()
        })),
        DurableStreamEventSummary::session(&successful_session),
        DurableStreamEventSummary::session(&failed_session),
        DurableStreamEventSummary::session(&session_result),
        DurableStreamEventSummary::session(&session_cancellation),
        DurableStreamEventSummary::session(&session_expired),
        DurableStreamEventSummary::session(&irrelevant_session),
        Some(DurableStreamEventSummary::terminal(&StreamTerminalRecord {
            origin: StreamTerminalOrigin::Control,
            ..successful_end.clone()
        })),
        Some(DurableStreamEventSummary::terminal(&StreamTerminalRecord {
            origin: StreamTerminalOrigin::Control,
            ..failed_end.clone()
        })),
        Some(DurableStreamEventSummary::terminal(&StreamTerminalRecord {
            origin: StreamTerminalOrigin::Control,
            terminal: StreamTerminal::ConsumerCancelled { details: None },
            ..successful_end.clone()
        })),
    ];
    assert_eq!(
        summaries[1],
        Some(DurableStreamEventSummary::Items { item_count: 3 })
    );
    assert_eq!(
        summaries[2],
        Some(DurableStreamEventSummary::Terminal {
            outcome: DurableStreamTerminalOutcome::Finished,
            origin: StreamTerminalOrigin::Source,
        })
    );
    assert_eq!(
        summaries[3],
        Some(DurableStreamEventSummary::Terminal {
            outcome: DurableStreamTerminalOutcome::Failed,
            origin: StreamTerminalOrigin::Source,
        })
    );
    assert_eq!(
        summaries[4],
        Some(DurableStreamEventSummary::Terminal {
            outcome: DurableStreamTerminalOutcome::ConsumerCancelled,
            origin: StreamTerminalOrigin::Source,
        })
    );
    assert_eq!(
        summaries[5],
        Some(DurableStreamEventSummary::SessionFinished {
            outcome: DurableStreamOutcome::Success
        })
    );
    assert_eq!(
        summaries[6],
        Some(DurableStreamEventSummary::SessionFinished {
            outcome: DurableStreamOutcome::Error
        })
    );
    assert_eq!(summaries[7], Some(DurableStreamEventSummary::SessionResult));
    assert_eq!(
        summaries[8],
        Some(DurableStreamEventSummary::SessionCancellation)
    );
    assert_eq!(
        summaries[9],
        Some(DurableStreamEventSummary::SessionExpired)
    );
    assert_eq!(summaries[10], None);
    assert_ne!(summaries[2], summaries[11]);
    assert_ne!(summaries[3], summaries[12]);
    assert_ne!(summaries[4], summaries[13]);

    for (index, summary) in summaries.into_iter().enumerate() {
        let records = [
            OplogPayload::External {
                payload_id: PayloadId::new(),
                md5_hash: vec![index as u8; 16],
                cached: None,
            },
            OplogPayload::SerializedInline {
                bytes: vec![index as u8, 0xff],
                cached: None,
            },
        ];
        for record in records {
            let entry = OplogEntry::StreamSession {
                timestamp: Timestamp::now_utc().rounded(),
                entity_parent_start_index: None,
                summary: summary.clone(),
                record,
                tool_contract: None,
            };
            let bytes = crate::serialization::serialize(&entry).unwrap();
            let decoded: OplogEntry = crate::serialization::deserialize(&bytes).unwrap();
            assert_eq!(decoded, entry);
            let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
                entry.clone().try_into().unwrap();
            assert_eq!(OplogEntry::try_from(proto).unwrap(), entry);
        }
    }
}

#[test]
fn stream_terminal_binary_and_raw_public_protobuf_roundtrip() {
    use crate::model::durable_stream::{
        LocalStreamId, StreamError, StreamOffset, StreamTerminal, StreamTerminalAuthor,
        StreamTerminalOrigin, StreamTerminalRecord,
    };
    use crate::model::oplog::public_oplog_entry::StreamTerminalParams;
    use crate::model::oplog::raw_types::DurableStreamEventSummary;

    let declared = (17u32, "declared failure".to_string())
        .into_typed_schema_value()
        .unwrap();
    for (origin, terminal) in [
        StreamTerminal::Finished,
        StreamTerminal::Failed(StreamError::Failed(Box::new(declared))),
        StreamTerminal::Failed(StreamError::Trapped("trap".into())),
        StreamTerminal::Failed(StreamError::Cancelled),
        StreamTerminal::Failed(StreamError::Abandoned),
        StreamTerminal::Failed(StreamError::Interrupted("session deleted".into())),
        StreamTerminal::Failed(StreamError::ResourceExhausted("retained bytes".into())),
        StreamTerminal::ConsumerCancelled {
            details: Some("reader dropped".into()),
        },
        StreamTerminal::ConsumerCancelled { details: None },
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
        };
        let timestamp = Timestamp::now_utc().rounded();
        let public = PublicOplogEntry::StreamTerminal(StreamTerminalParams {
            timestamp,
            record: record.clone().into_typed_schema_value().unwrap(),
        });
        assert!(public.matches(&CompiledQuery::parse("stream-terminal").unwrap()));
        let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            public.clone().try_into().unwrap();
        assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), public);
        let record_bytes = crate::serialization::serialize(&record).unwrap();
        assert_eq!(
            crate::serialization::deserialize::<StreamTerminalRecord>(&record_bytes).unwrap(),
            record
        );
        let entry = OplogEntry::StreamTerminal {
            timestamp,
            entity_parent_start_index: None,
            summary: Some(DurableStreamEventSummary::terminal(&record)),
            record: OplogPayload::Inline(Box::new(record.clone())),
        };
        assert_eq!(
            super::OplogEnrichmentEntry::try_from(public).unwrap(),
            super::OplogEnrichmentEntry::Other(entry)
        );
        let entry = OplogEntry::StreamTerminal {
            timestamp,
            entity_parent_start_index: None,
            summary: Some(DurableStreamEventSummary::terminal(&record)),
            record: OplogPayload::SerializedInline {
                bytes: crate::serialization::serialize(&record).unwrap(),
                cached: None,
            },
        };
        let bytes = crate::serialization::serialize(&entry).unwrap();
        assert_eq!(
            crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap(),
            entry
        );
        let mut scoped_entry = entry;
        if let OplogEntry::StreamTerminal {
            entity_parent_start_index,
            ..
        } = &mut scoped_entry
        {
            *entity_parent_start_index = Some(OplogIndex::from_u64(2));
        }
        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            scoped_entry.clone().try_into().unwrap();
        assert_eq!(OplogEntry::try_from(proto).unwrap(), scoped_entry);
    }
}

#[test]
fn raw_durable_stream_summary_protobuf_rejects_invalid_fields() {
    use crate::model::oplog::raw_types::DurableStreamEventSummary;
    use golem_api_grpc::proto::golem::worker::RawDurableStreamEventSummary;
    use golem_api_grpc::proto::golem::worker::raw_durable_stream_event_summary::{Kind, Outcome};

    let invalid = [
        RawDurableStreamEventSummary {
            kind: 99,
            item_count: None,
            outcome: None,
            terminal_origin: None,
        },
        RawDurableStreamEventSummary {
            kind: Kind::SessionFinished as i32,
            item_count: None,
            outcome: Some(99),
            terminal_origin: None,
        },
        RawDurableStreamEventSummary {
            kind: Kind::Items as i32,
            item_count: None,
            outcome: None,
            terminal_origin: None,
        },
        RawDurableStreamEventSummary {
            kind: Kind::SessionFinished as i32,
            item_count: None,
            outcome: None,
            terminal_origin: None,
        },
        RawDurableStreamEventSummary {
            kind: Kind::Registered as i32,
            item_count: Some(3),
            outcome: None,
            terminal_origin: None,
        },
        RawDurableStreamEventSummary {
            kind: Kind::TerminalConsumerCancelled as i32,
            item_count: None,
            outcome: Some(Outcome::Success as i32),
            terminal_origin: Some(0),
        },
        RawDurableStreamEventSummary {
            kind: Kind::TerminalFinished as i32,
            item_count: None,
            outcome: None,
            terminal_origin: None,
        },
        RawDurableStreamEventSummary {
            kind: Kind::TerminalFinished as i32,
            item_count: None,
            outcome: None,
            terminal_origin: Some(99),
        },
        RawDurableStreamEventSummary {
            kind: Kind::Registered as i32,
            item_count: None,
            outcome: None,
            terminal_origin: Some(0),
        },
    ];
    for summary in invalid {
        assert!(DurableStreamEventSummary::try_from(summary).is_err());
    }
}

#[test]
fn observational_start_public_protobuf_roundtrip() {
    let owner = OplogIndex::from_u64(12);
    let entry = PublicOplogEntry::Start(StartParams {
        timestamp: Timestamp::now_utc().rounded(),
        parent_start_index: Some(OplogIndex::from_u64(13)),
        function_name: "wasi:http/outgoing-handler::handle".to_string(),
        invocation_id: None,
        observational_owner: Some(owner),
        request: None,
        durable_function_type: PublicDurableFunctionType::WriteRemote(Empty {}),
        span_started: None,
        denial: None,
    });

    let proto: golem_api_grpc::proto::golem::worker::OplogEntry = entry.clone().try_into().unwrap();
    assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), entry);
}

#[test]
fn denied_start_public_protobuf_roundtrip() {
    let entry = PublicOplogEntry::Start(StartParams {
        timestamp: Timestamp::now_utc().rounded(),
        parent_start_index: None,
        function_name: "keyvalue::eventual::set".to_string(),
        invocation_id: None,
        observational_owner: None,
        request: None,
        durable_function_type: PublicDurableFunctionType::WriteRemote(Empty {}),
        span_started: None,
        denial: Some("access denied".to_string()),
    });

    let proto: golem_api_grpc::proto::golem::worker::OplogEntry = entry.clone().try_into().unwrap();
    assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), entry);
}

#[test]
fn entity_attribution_public_protobuf_and_json_roundtrip() {
    let ancestor = PublicEntityInvocation {
        entity: PublicAgentEntity {
            kind: PublicAgentEntityKind::ToolMiddleware,
            name: "audit".to_string(),
        },
        start_index: OplogIndex::from_u64(7),
        call_mode: PublicEntityCallMode::Synchronous,
        operation: None,

        env_overlay: None,
    };
    let invocation = PublicEntityInvocation {
        entity: PublicAgentEntity {
            kind: PublicAgentEntityKind::Tool,
            name: "lookup".to_string(),
        },
        start_index: OplogIndex::from_u64(11),
        call_mode: PublicEntityCallMode::Asynchronous,
        operation: Some(PublicEntityInvocationOperation::Tool(
            PublicToolInvocationOperation {
                command_path: vec!["bin".to_string(), "lookup".to_string()],
                has_stdin: false,
                has_stdout: true,
                declares_stdout: true,
                has_stderr: true,
                declares_stderr: true,
            },
        )),
        env_overlay: Some(
            [("LINES".to_string(), "40".to_string())]
                .into_iter()
                .collect(),
        ),
    };
    let entry = PublicOplogEntryWithIndex {
        oplog_index: OplogIndex::from_u64(13),
        attribution: PublicOplogEntryAttribution::entity(PublicEntityInvocationContext {
            invocation,
            ancestors: vec![ancestor],
        }),
        entry: PublicOplogEntry::RemoveRetryPolicy(RemoveRetryPolicyParams {
            timestamp: Timestamp::now_utc().rounded(),
            name: "policy".to_string(),
            invocation_id: None,
        }),
    };

    let proto: golem_api_grpc::proto::golem::worker::OplogEntryWithIndex =
        entry.clone().try_into().unwrap();
    let decoded: PublicOplogEntryWithIndex = proto.try_into().unwrap();
    assert_eq!(decoded, entry);

    let json = serde_json::to_value(&entry).unwrap();
    assert_eq!(json["attribution"]["type"], "Entity");
    assert_eq!(
        json["attribution"]["ancestors"][0]["entity"]["kind"],
        "toolMiddleware"
    );
    assert_eq!(
        json["attribution"]["invocation"]["operation"]["type"],
        "Tool"
    );
    assert_eq!(
        json["attribution"]["invocation"]["envOverlay"]["LINES"],
        "40"
    );
    assert!(json["attribution"]["ancestors"][0]["envOverlay"].is_null());
}

#[test]
fn entity_attribution_public_protobuf_rejects_invalid_start_index() {
    let invocation = PublicEntityInvocation {
        entity: PublicAgentEntity {
            kind: PublicAgentEntityKind::Tool,
            name: "lookup".to_string(),
        },
        start_index: OplogIndex::from_u64(11),
        call_mode: PublicEntityCallMode::Synchronous,
        operation: None,

        env_overlay: None,
    };
    let mut proto: golem_api_grpc::proto::golem::worker::PublicEntityInvocation = invocation.into();

    proto.start_index = None;
    assert_eq!(
        PublicEntityInvocation::try_from(proto.clone()).unwrap_err(),
        "Missing entity start index"
    );

    proto.start_index = Some(0);
    assert_eq!(
        PublicEntityInvocation::try_from(proto).unwrap_err(),
        "Invalid entity start index: 0"
    );
}

#[test]
fn entity_attribution_raw_protobuf_roundtrip() {
    let parent_start_index = Some(OplogIndex::from_u64(17));
    let entries = vec![
        OplogEntry::remove_retry_policy(
            parent_start_index,
            Some(DurableInvocationId::new(OplogIndex::from_u64(9), 2)),
            "policy".to_string(),
        ),
        OplogEntry::Log {
            timestamp: Timestamp::now_utc().rounded(),
            invocation: None,
            parent_start_index,
            level: LogLevel::Info,
            context: "entity".to_string(),
            message: "message".to_string(),
            trace_context: None,
        },
    ];

    for entry in entries {
        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            entry.clone().try_into().unwrap();
        assert_eq!(OplogEntry::try_from(proto).unwrap(), entry);
    }

    let mut invalid: golem_api_grpc::proto::golem::worker::RawOplogEntry =
        OplogEntry::remove_retry_policy(parent_start_index, None, "policy".to_string())
            .try_into()
            .unwrap();
    invalid.entity_parent_start_index = Some(0);
    assert_eq!(
        OplogEntry::try_from(invalid).unwrap_err(),
        "Invalid entity parent Start index: 0"
    );
}

/// Build a single-root [`TypedSchemaValue`] fixture from an anonymous schema
/// root and a value tree.
fn typed(root: SchemaType, value: SchemaValue) -> TypedSchemaValue {
    TypedSchemaValue::new(SchemaGraph::anonymous(root), value)
}

fn test_card(card_id: CardId) -> Card {
    Card {
        card_id,
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    }
}

fn phase_four_fixture_card() -> Card {
    Card {
        card_id: CardId(Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap()),
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: "2026-01-02T03:04:05Z".parse().unwrap(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    }
}

fn nf(name: &str, body: SchemaType) -> NamedFieldType {
    NamedFieldType {
        name: name.to_string(),
        body,
        metadata: Default::default(),
    }
}

fn vc(name: &str, payload: Option<SchemaType>) -> VariantCaseType {
    VariantCaseType {
        name: name.to_string(),
        payload,
        metadata: Default::default(),
    }
}

#[test]
fn create_serialization_poem_serde_equivalence() {
    use crate::model::component::ComponentRevision;

    let entry = PublicOplogEntry::Create(CreateParams {
        standalone_tool: None,
        owner_kind: crate::model::agent::OwnerKind::ComponentAgent,
        timestamp: Timestamp::now_utc().rounded(),
        agent_id: AgentId::from_parts(7, 1),
        agent_type_name: Some(crate::model::agent::AgentTypeName("Counter".to_string())),
        agent_mode: crate::base_model::agent::AgentMode::Durable,
        component_revision: ComponentRevision::new(1).unwrap(),
        env: vec![("x".to_string(), "y".to_string())]
            .into_iter()
            .collect(),
        created_by: AccountId::new(),
        local_agent_config: vec![PublicTypedAgentConfigEntry {
            path: vec!["foo".to_string(), "bar".to_string()],
            value: 1i32.into_typed_schema_value().unwrap(),
        }],
        environment_id: EnvironmentId::new(),
        parent: Some(AgentId::from_parts(7, 2)),
        component_size: 100_000_000,
        initial_total_linear_memory_size: 200_000_000,
        initial_active_plugins: BTreeSet::from_iter(vec![PluginInstallationDescription {
            installation_id: PluginInstallationId::new(),
            installation_name: "test-installation".to_string(),
            plugin_priority: PluginPriority(0),
            plugin_name: "plugin1".to_string(),
            plugin_version: "1".to_string(),
            parameters: BTreeMap::new(),
        }]),
        instance_id: Uuid::new_v4(),
        never_live: true,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
    for owner_kind in [
        crate::model::agent::OwnerKind::ComponentAgent,
        crate::model::agent::OwnerKind::OplogProcessor,
        crate::model::agent::OwnerKind::StandaloneTool,
    ] {
        let mut entry = entry.clone();
        let PublicOplogEntry::Create(parameters) = &mut entry else {
            unreachable!()
        };
        parameters.owner_kind = owner_kind;
        let serialized = entry.to_json_string();
        assert_eq!(
            serde_json::from_str::<PublicOplogEntry>(&serialized).unwrap(),
            entry
        );
        let mut proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            entry.clone().try_into().unwrap();
        assert_eq!(
            super::OplogEnrichmentEntry::try_from(proto.clone()).unwrap(),
            super::OplogEnrichmentEntry::try_from(entry).unwrap()
        );
        let Some(golem_api_grpc::proto::golem::worker::oplog_entry::Entry::Create(create)) =
            &mut proto.entry
        else {
            unreachable!()
        };
        assert_eq!(create.owner_kind, i32::from(owner_kind));
        create.owner_kind = i32::MAX;
        assert!(super::OplogEnrichmentEntry::try_from(proto).is_err());
    }
    let proto: golem_api_grpc::proto::golem::worker::OplogEntry = entry.clone().try_into().unwrap();
    assert_eq!(PublicOplogEntry::try_from(proto.clone()).unwrap(), entry);
    let projected = super::OplogEnrichmentEntry::try_from(proto).unwrap();
    assert_eq!(
        projected,
        super::OplogEnrichmentEntry::try_from(entry.clone()).unwrap()
    );
    let super::OplogEnrichmentEntry::CreateProjection {
        timestamp,
        parameters,
    } = projected
    else {
        panic!("expected Create projection");
    };
    let PublicOplogEntry::Create(supplied) = entry else {
        unreachable!()
    };
    assert_eq!(timestamp, supplied.timestamp);
    assert_eq!(parameters.agent_id, supplied.agent_id);
    assert_eq!(parameters.instance_id, supplied.instance_id);
    assert!(parameters.never_live);
    assert_eq!(parameters.component_revision, supplied.component_revision);
    assert_eq!(
        parameters.local_agent_config[0].path,
        supplied.local_agent_config[0].path
    );
}

#[test]
fn authoritative_create_roundtrips_independent_identity_and_optional_keys() {
    use super::{CreateParameters, CreateRequest, CreateRequestKind, OplogEnrichmentEntry};
    use crate::model::agent::{AgentMode, AgentTypeName, OwnerKind};
    use crate::model::invocation_context::{
        AttributeValue, InvocationContextSpan, InvocationContextStack,
    };

    let mut creator_context = InvocationContextStack::new(
        TraceId::generate(),
        InvocationContextSpan::external_parent(SpanId::generate()),
        vec!["vendor=creator".to_string()],
    );
    creator_context.push(
        InvocationContextSpan::local()
            .rounded()
            .parent(Some(creator_context.spans.first().clone()))
            .with_attributes(BTreeMap::from([(
                "request".to_string(),
                AttributeValue::String("create".to_string()),
            )]))
            .build(),
    );
    let creator = crate::base_model::caller::test_support::sample_caller();
    let mut requests = [
        CreateRequestKind::GetOrCreate,
        CreateRequestKind::Exclusive,
        CreateRequestKind::Unkeyed,
        CreateRequestKind::Fork,
    ]
    .into_iter()
    .enumerate()
    .map(|(index, kind)| {
        let request = CreateRequest::new(
            kind,
            (index % 2 == 0).then(|| IdempotencyKey::new(format!("create-{index}"))),
            creator.clone(),
            &creator_context,
        );
        let request = CreateRequest {
            parent_invocation: sample_parent_invocations()[index].clone(),
            ..request
        };
        if index % 2 == 1 {
            request.with_ancestors(sample_ancestors())
        } else {
            request
        }
    })
    .cycle();
    let recorded = requests.next().unwrap();
    assert_eq!(recorded.invocation_context().to_oplog_data().len(), 2);
    assert_eq!(
        recorded.invocation_context().to_oplog_data(),
        creator_context.to_oplog_data()
    );
    assert_eq!(
        recorded.invocation_context().trace_id,
        creator_context.trace_id
    );

    for agent_type_name in [None, Some(AgentTypeName("StoredType".to_string()))] {
        for (canonical_key, constructor_parameters) in [
            (None, None),
            (None, Some("\"parameter\"".to_string())),
            (
                Some("StructuralType(\"parameter\")".to_string()),
                Some("\"parameter\"".to_string()),
            ),
        ] {
            let component_id = ComponentId::new();
            let entry = OplogEntry::Create {
                timestamp: Timestamp::now_utc().rounded(),
                parameters: Box::new(CreateParameters {
                    standalone_tool: None,
                    component_id: Some(component_id),
                    agent_type_name: agent_type_name.clone(),
                    canonical_key,
                    constructor_parameters,
                    agent_id: AgentId::from_parts(7, 4),
                    owner_kind: OwnerKind::ComponentAgent,
                    agent_mode: AgentMode::Durable,
                    component_revision: ComponentRevision::new(7).unwrap(),
                    env: vec![("key".into(), "value".into())],
                    environment_id: EnvironmentId::new(),
                    created_by: AccountId::new(),
                    parent: None,
                    component_size: 17,
                    initial_total_linear_memory_size: 29,
                    initial_active_plugins: Default::default(),
                    local_agent_config: vec![],
                    instance_id: Uuid::new_v4(),
                    create_request: requests.next().unwrap(),
                    never_live: agent_type_name.is_some(),
                }),
            };
            let bytes = crate::serialization::serialize(&entry).unwrap();
            assert_eq!(
                crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap(),
                entry
            );
            let mut proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
                entry.clone().try_into().unwrap();
            assert_eq!(OplogEntry::try_from(proto.clone()).unwrap(), entry);
            let OplogEnrichmentEntry::CreateProjection { parameters, .. } =
                OplogEnrichmentEntry::from(entry.clone())
            else {
                unreachable!()
            };
            assert_eq!(parameters.never_live, agent_type_name.is_some());
            for owner_kind in [
                OwnerKind::ComponentAgent,
                OwnerKind::OplogProcessor,
                OwnerKind::StandaloneTool,
            ] {
                let mut entry = entry.clone();
                let OplogEntry::Create { parameters, .. } = &mut entry else {
                    unreachable!()
                };
                parameters.owner_kind = owner_kind;
                let bytes = crate::serialization::serialize(&entry).unwrap();
                assert_eq!(
                    crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap(),
                    entry
                );
                let mut proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
                    entry.clone().try_into().unwrap();
                assert_eq!(OplogEntry::try_from(proto.clone()).unwrap(), entry);
                let Some(golem_api_grpc::proto::golem::worker::raw_oplog_entry::Entry::Create(
                    create,
                )) = &mut proto.entry
                else {
                    unreachable!()
                };
                assert_eq!(create.owner_kind, i32::from(owner_kind));
                create.owner_kind = i32::MAX;
                assert!(OplogEntry::try_from(proto).is_err());
            }
            let Some(golem_api_grpc::proto::golem::worker::raw_oplog_entry::Entry::Create(create)) =
                &mut proto.entry
            else {
                panic!("expected Create");
            };
            let mut without_caller = create.clone();
            without_caller
                .create_request
                .as_mut()
                .expect("create request")
                .caller = None;
            let mut proto_without_caller = proto.clone();
            let Some(golem_api_grpc::proto::golem::worker::raw_oplog_entry::Entry::Create(
                create_without_caller,
            )) = &mut proto_without_caller.entry
            else {
                unreachable!()
            };
            *create_without_caller = without_caller;
            assert_eq!(
                OplogEntry::try_from(proto_without_caller).unwrap_err(),
                "Missing create request caller"
            );
            let Some(golem_api_grpc::proto::golem::worker::raw_oplog_entry::Entry::Create(create)) =
                &mut proto.entry
            else {
                unreachable!()
            };
            // A standalone host tool has no component, so its `Create` names none.
            create.component_id = None;
            let mut componentless = entry.clone();
            let OplogEntry::Create { parameters, .. } = &mut componentless else {
                unreachable!()
            };
            parameters.component_id = None;
            assert_eq!(OplogEntry::try_from(proto).unwrap(), componentless);
            let projection = OplogEnrichmentEntry::from(entry);
            let bytes = crate::serialization::serialize(&projection).unwrap();
            assert_eq!(
                crate::serialization::deserialize::<OplogEnrichmentEntry>(&bytes).unwrap(),
                projection
            );
        }
    }
}

#[test]
fn start_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::Start(StartParams {
        timestamp: Timestamp::now_utc().rounded(),
        parent_start_index: None,
        function_name: "test".to_string(),
        invocation_id: None,
        observational_owner: Some(OplogIndex::from_u64(7)),
        request: Some(typed(
            SchemaType::string(),
            SchemaValue::String("test".to_string()),
        )),
        durable_function_type: PublicDurableFunctionType::ReadRemote(Empty {}),
        span_started: None,
        denial: None,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn start_with_span_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::Start(StartParams {
        timestamp: Timestamp::now_utc().rounded(),
        parent_start_index: None,
        function_name: "rpc".to_string(),
        invocation_id: None,
        observational_owner: None,
        request: None,
        durable_function_type: PublicDurableFunctionType::ReadRemote(Empty {}),
        span_started: Some(PublicSpanStarted {
            span_id: SpanId::generate(),
            trace_id: TraceId::generate(),
            trace_states: vec!["origin=one".into()],
            parent_span_id: Some(SpanId::generate()),
            links: vec![PublicSpanLink {
                trace_id: TraceId::generate(),
                span_id: SpanId::generate(),
                trace_states: vec!["linked=one".into()],
            }],
            started_at: Timestamp::now_utc().rounded(),
            attributes: vec![PublicAttribute {
                key: "name".into(),
                value: PublicAttributeValue::String(StringAttributeValue {
                    value: "rpc".into(),
                }),
            }],
            kind: PublicSpanKind::Client,
        }),
        denial: None,
    });

    let poem_json = entry.to_json_string();
    let serde_json = serde_json::to_string(&entry).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&poem_json).unwrap(),
        serde_json::from_str::<serde_json::Value>(&serde_json).unwrap()
    );
    assert!(poem_json.contains(r#""kind":"client""#));
    assert_eq!(
        serde_json::from_str::<PublicOplogEntry>(&poem_json).unwrap(),
        entry
    );
}

#[test]
fn end_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::End(EndParams {
        timestamp: Timestamp::now_utc().rounded(),
        start_index: crate::base_model::OplogIndex::from_u64(7),
        response: Some(typed(
            SchemaType::list(SchemaType::u64()),
            SchemaValue::List {
                elements: vec![SchemaValue::U64(1)],
            },
        )),
        forced_commit: false,
        span_finished: None,
        span_attributes: None,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn start_with_handle_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::Start(StartParams {
        timestamp: Timestamp::now_utc().rounded(),
        parent_start_index: Some(crate::base_model::OplogIndex::from_u64(3)),
        function_name: "golem:rpc/wasm-rpc.{invoke-and-await}".to_string(),
        invocation_id: None,
        observational_owner: None,
        request: Some(typed(
            SchemaType::record(vec![
                nf("uri", SchemaType::string()),
                nf("resource-id", SchemaType::u64()),
            ]),
            SchemaValue::Record {
                fields: vec![
                    SchemaValue::String("urn:worker:component-id/worker-name".to_string()),
                    SchemaValue::U64(42),
                ],
            },
        )),
        durable_function_type: PublicDurableFunctionType::WriteRemote(Empty {}),
        span_started: None,
        denial: None,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn start_with_complex_values_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::Start(StartParams {
        timestamp: Timestamp::now_utc().rounded(),
        parent_start_index: None,
        function_name: "wasi:keyvalue/store.{get}".to_string(),
        invocation_id: None,
        observational_owner: None,
        request: Some(typed(
            SchemaType::record(vec![
                nf("name", SchemaType::string()),
                nf(
                    "data",
                    SchemaType::option(SchemaType::list(SchemaType::u8())),
                ),
                nf(
                    "status",
                    SchemaType::result(ResultSpec {
                        ok: Some(Box::new(SchemaType::tuple(vec![
                            SchemaType::bool(),
                            SchemaType::f64(),
                        ]))),
                        err: None,
                    }),
                ),
                nf(
                    "kind",
                    SchemaType::variant(vec![
                        vc("none", Some(SchemaType::string())),
                        vc("some", Some(SchemaType::s32())),
                    ]),
                ),
                nf(
                    "perms",
                    SchemaType::flags(vec![
                        "read".to_string(),
                        "write".to_string(),
                        "exec".to_string(),
                    ]),
                ),
                nf(
                    "color",
                    SchemaType::r#enum(vec![
                        "red".to_string(),
                        "green".to_string(),
                        "blue".to_string(),
                    ]),
                ),
            ]),
            SchemaValue::Record {
                fields: vec![
                    SchemaValue::String("key".to_string()),
                    SchemaValue::Option {
                        inner: Some(Box::new(SchemaValue::List {
                            elements: vec![SchemaValue::U8(1), SchemaValue::U8(2)],
                        })),
                    },
                    SchemaValue::Result(ResultValuePayload::Ok {
                        value: Some(Box::new(SchemaValue::Tuple {
                            elements: vec![SchemaValue::Bool(true), SchemaValue::F64(1.23)],
                        })),
                    }),
                    SchemaValue::Variant(VariantValuePayload {
                        case: 1,
                        payload: Some(Box::new(SchemaValue::S32(-42))),
                    }),
                    SchemaValue::Flags {
                        bits: vec![true, false, true],
                    },
                    SchemaValue::Enum { case: 2 },
                ],
            },
        )),
        durable_function_type: PublicDurableFunctionType::ReadRemote(Empty {}),
        span_started: None,
        denial: None,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn matcher_matches_payload_less_variant_case_name() {
    let entry = PublicOplogEntry::Start(StartParams {
        timestamp: Timestamp::now_utc().rounded(),
        parent_start_index: None,
        function_name: "test".to_string(),
        invocation_id: None,
        observational_owner: None,
        request: Some(typed(
            SchemaType::variant(vec![vc("none", None), vc("some", Some(SchemaType::u32()))]),
            SchemaValue::Variant(VariantValuePayload {
                case: 0,
                payload: None,
            }),
        )),
        durable_function_type: PublicDurableFunctionType::ReadRemote(Empty {}),
        span_started: None,
        denial: None,
    });

    assert!(entry.matches(&CompiledQuery::parse("none").unwrap()));
    assert!(entry.matches(&CompiledQuery::parse("request:none").unwrap()));
}

#[test]
fn matcher_matches_variant_payload_under_case_path() {
    let entry = PublicOplogEntry::Start(StartParams {
        timestamp: Timestamp::now_utc().rounded(),
        parent_start_index: None,
        function_name: "test".to_string(),
        invocation_id: None,
        observational_owner: None,
        request: Some(typed(
            SchemaType::variant(vec![vc("none", None), vc("some", Some(SchemaType::u32()))]),
            SchemaValue::Variant(VariantValuePayload {
                case: 1,
                payload: Some(Box::new(SchemaValue::U32(42))),
            }),
        )),
        durable_function_type: PublicDurableFunctionType::ReadRemote(Empty {}),
        span_started: None,
        denial: None,
    });

    assert!(entry.matches(&CompiledQuery::parse("some").unwrap()));
    assert!(entry.matches(&CompiledQuery::parse("request.some:42").unwrap()));
}

/// The fields `entry-type` and `function-name` match only the type of the entry and the function
/// name of a `Start`, also when a payload has a field with the same name. A search without a
/// field still matches the payload.
#[test]
fn entry_type_and_function_name_match_only_the_entry_metadata() {
    let start = |function_name: &str| {
        PublicOplogEntry::Start(StartParams {
            timestamp: Timestamp::now_utc().rounded(),
            parent_start_index: None,
            function_name: function_name.to_string(),
            invocation_id: None,
            observational_owner: None,
            request: Some(typed(
                SchemaType::record(vec![nf("url", SchemaType::string())]),
                SchemaValue::Record {
                    fields: vec![SchemaValue::String("golem::api::get_promise_result".into())],
                },
            )),
            durable_function_type: PublicDurableFunctionType::WriteRemote(Empty {}),
            span_started: None,
            denial: None,
        })
    };
    let frame = PublicOplogEntry::HostStreamFrame(
        crate::model::oplog::public_oplog_entry::HostStreamFrameParams {
            timestamp: Timestamp::now_utc().rounded(),
            parent_start_index: OplogIndex::from_u64(2),
            kind: crate::model::oplog::HostStreamKind::P3HttpRequestBody,
            payload: typed(
                SchemaType::record(vec![
                    nf("entry-type", SchemaType::string()),
                    nf("function-name", SchemaType::string()),
                ]),
                SchemaValue::Record {
                    fields: vec![
                        SchemaValue::String("Start".into()),
                        SchemaValue::String("http::client::send".into()),
                    ],
                },
            ),
        },
    );
    let send = start("http::client::send");
    let matches = |entry: &PublicOplogEntry, query: &str| {
        entry.matches(&CompiledQuery::parse(query).unwrap())
    };

    assert!(matches(&send, "entry-type:/^Start$/"));
    assert!(matches(&send, "function-name:/^http::client::send$/"));
    assert!(matches(&send, "function-name:client"));
    assert!(!matches(&send, "entry-type:/^End$/"));
    assert!(!matches(
        &send,
        "function-name:/^golem::api::get_promise_result$/"
    ));
    assert!(matches(&send, "\"golem::api::get_promise_result\""));
    assert!(matches(&frame, "entry-type:/^HostStreamFrame$/"));
    assert!(!matches(&frame, "entry-type:/^Start$/"));
    assert!(!matches(&frame, "function-name:/^http::client::send$/"));
    assert!(matches(&frame, "\"http::client::send\""));
}

/// A field path matches in any case, with the lowercase of the whole name: the key `ΟΣ` of a span
/// attribute ends with a final sigma, which lowercases to `ς` and not to `σ`.
#[test]
fn a_field_path_matches_a_non_ascii_key_in_any_case() {
    let entry = PublicOplogEntry::Start(StartParams {
        timestamp: Timestamp::now_utc().rounded(),
        parent_start_index: None,
        function_name: "test".to_string(),
        invocation_id: None,
        observational_owner: None,
        request: None,
        durable_function_type: PublicDurableFunctionType::ReadRemote(Empty {}),
        span_started: Some(PublicSpanStarted {
            span_id: SpanId::generate(),
            trace_id: TraceId::generate(),
            trace_states: vec![],
            parent_span_id: None,
            links: vec![],
            started_at: Timestamp::now_utc().rounded(),
            attributes: vec![PublicAttribute {
                key: "ΟΣ".into(),
                value: PublicAttributeValue::String(StringAttributeValue {
                    value: "needle".into(),
                }),
            }],
            kind: PublicSpanKind::Internal,
        }),
        denial: None,
    });

    for query in [
        "span-started.attributes.ΟΣ:needle",
        "span-started.attributes.ος:needle",
        "SPAN-STARTED.attributes.ΟΣ:needle",
    ] {
        assert!(
            entry.matches(&CompiledQuery::parse(query).unwrap()),
            "{query}"
        );
    }
}

#[test]
fn secret_disguise_payloads_preserve_identity_and_recorded_holder() {
    use crate::base_model::oplog::secret::{SecretStandInIdentity, SecretStandInRef};
    use crate::model::oplog::payload::types::SecretEgressError;
    use crate::model::oplog::payload::{HostRequestSecretDisguise, HostResponseSecretDisguised};
    use crate::schema::schema_value::SecretOwner;
    use crate::schema::{FromSchema, IntoTypedSchemaValue};

    let identity = SecretStandInIdentity {
        environment_id: Uuid::from_u128(13).into(),
        owner: SecretOwner::Agent {
            agent_id: AgentId::from_parts(3, 7).as_uuid(),
            fingerprint: Uuid::from_u128(29),
        },
        secret_id: Uuid::from_u128(31),
    };
    let request = HostRequestSecretDisguise {
        identity: identity.clone(),
        config_key: Some(vec!["service".into(), "token".into()]),
    };
    let typed = request.clone().into_typed_schema_value().unwrap();
    assert_eq!(
        HostRequestSecretDisguise::from_value(typed.value()).unwrap(),
        request
    );
    let restored: HostRequestSecretDisguise =
        crate::serialization::deserialize(&crate::serialization::serialize(&request).unwrap())
            .unwrap();
    assert_eq!(restored, request);

    let reference = SecretStandInRef {
        holder_environment_id: Uuid::from_u128(37).into(),
        holder: AgentId::from_parts(5, 11),
        identity,
        path: vec!["service".into(), "token".into()],
    };
    for result in [
        Ok(reference),
        Err(SecretEgressError::UnsupportedInvocation),
        Err(SecretEgressError::UnsupportedOwner),
        Err(SecretEgressError::InvalidHandle),
        Err(SecretEgressError::HoldDenied),
        Err(SecretEgressError::NetworkDenied),
        Err(SecretEgressError::Unavailable),
        Err(SecretEgressError::DestinationRejected),
        Err(SecretEgressError::StandInUnavailable),
    ] {
        let response = HostResponseSecretDisguised { result };
        let typed = response.clone().into_typed_schema_value().unwrap();
        assert_eq!(
            HostResponseSecretDisguised::from_value(typed.value()).unwrap(),
            response
        );
        let restored: HostResponseSecretDisguised =
            crate::serialization::deserialize(&crate::serialization::serialize(&response).unwrap())
                .unwrap();
        assert_eq!(restored, response);
    }
}

#[test]
fn secret_verify_mac_payloads_round_trip() {
    use crate::base_model::oplog::secret::SecretStandInIdentity;
    use crate::model::agent_secret::AgentSecretRevision;
    use crate::model::oplog::payload::types::{
        SecretEgressError, SecretMacAlgorithm, SecretMacVerdict, SecretSignatureEncoding,
        SecretVerifyMacError,
    };
    use crate::model::oplog::payload::{HostRequestSecretVerifyMac, HostResponseSecretMacVerified};
    use crate::schema::schema_value::SecretOwner;
    use crate::schema::{FromSchema, IntoTypedSchemaValue};

    for (algorithm, encoding) in [
        (
            SecretMacAlgorithm::HmacSha1,
            Some(SecretSignatureEncoding::Base64),
        ),
        (
            SecretMacAlgorithm::HmacSha256,
            Some(SecretSignatureEncoding::Hex),
        ),
        (SecretMacAlgorithm::HmacSha256, None),
    ] {
        let request = HostRequestSecretVerifyMac {
            identity: SecretStandInIdentity {
                environment_id: Uuid::from_u128(13).into(),
                owner: SecretOwner::Environment,
                secret_id: Uuid::from_u128(31),
            },
            config_key: Some(vec!["service".into(), "token".into()]),
            algorithm,
            encoding,
        };
        let typed = request.clone().into_typed_schema_value().unwrap();
        assert_eq!(
            HostRequestSecretVerifyMac::from_value(typed.value()).unwrap(),
            request
        );
        let restored: HostRequestSecretVerifyMac =
            crate::serialization::deserialize(&crate::serialization::serialize(&request).unwrap())
                .unwrap();
        assert_eq!(restored, request);
    }

    let verdict = |valid| {
        Ok(SecretMacVerdict {
            path: vec!["service".into(), "token".into()],
            revision: AgentSecretRevision::new(5).unwrap(),
            valid,
        })
    };
    for result in [
        verdict(true),
        verdict(false),
        Err(SecretVerifyMacError::Refused(SecretEgressError::HoldDenied)),
        Err(SecretVerifyMacError::UnsupportedKey),
    ] {
        let response = HostResponseSecretMacVerified { result };
        let typed = response.clone().into_typed_schema_value().unwrap();
        assert_eq!(
            HostResponseSecretMacVerified::from_value(typed.value()).unwrap(),
            response
        );
        let restored: HostResponseSecretMacVerified =
            crate::serialization::deserialize(&crate::serialization::serialize(&response).unwrap())
                .unwrap();
        assert_eq!(restored, response);
    }
}

#[test]
fn matcher_matches_secret_stand_in_hint_names_and_path() {
    let entry = PublicOplogEntry::SecretStandInCreated(
        crate::model::oplog::public_oplog_entry::SecretStandInCreatedParams {
            timestamp: Timestamp::now_utc().rounded(),
            secret: "‹secret service.token›".to_string(),
        },
    );
    for query in [
        "secret-stand-in-created",
        "secretstandincreated",
        "secret:service.token",
    ] {
        assert!(
            entry.matches(&CompiledQuery::parse(query).unwrap()),
            "{query}"
        );
    }
    assert!(!entry.matches(&CompiledQuery::parse("secret:other.token").unwrap()));
}

#[test]
fn matcher_matches_secret_reveal_request_payload() {
    let secret_id = Uuid::parse_str("00000000-0000-0000-0000-000000000123").unwrap();
    let request = HostRequestSecretReveal {
        identity: crate::base_model::oplog::secret::SecretStandInIdentity {
            environment_id: crate::model::environment::EnvironmentId(Uuid::nil()),
            owner: golem_schema::schema::schema_value::SecretOwner::Environment,
            secret_id,
        },
        expected_type: SchemaGraph::anonymous(SchemaType::string()),
    }
    .into_typed_schema_value()
    .expect("secret reveal request must be schema-encodable");

    let entry = PublicOplogEntry::Start(StartParams {
        timestamp: Timestamp::now_utc().rounded(),
        parent_start_index: None,
        function_name: "golem::secrets::reveal".to_string(),
        invocation_id: None,
        observational_owner: None,
        request: Some(request),
        durable_function_type: PublicDurableFunctionType::ReadRemote(Empty {}),
        span_started: None,
        denial: None,
    });

    assert!(entry.matches(&CompiledQuery::parse("reveal").unwrap()));
    assert!(
        entry.matches(
            &CompiledQuery::parse(
                "request.identity.secret_id:00000000-0000-0000-0000-000000000123"
            )
            .unwrap()
        )
    );
}

#[test]
fn matcher_matches_span_started_trace_context() {
    let parent_span_id = SpanId::generate();
    let linked_trace_id = TraceId::generate();
    let linked_span_id = SpanId::generate();
    let entry = PublicOplogEntry::Start(StartParams {
        timestamp: Timestamp::now_utc().rounded(),
        parent_start_index: None,
        function_name: "rpc".into(),
        invocation_id: None,
        observational_owner: None,
        request: None,
        durable_function_type: PublicDurableFunctionType::ReadRemote(Empty {}),
        span_started: Some(PublicSpanStarted {
            span_id: SpanId::generate(),
            trace_id: TraceId::generate(),
            trace_states: vec!["originstate".into()],
            parent_span_id: Some(parent_span_id.clone()),
            links: vec![PublicSpanLink {
                trace_id: linked_trace_id.clone(),
                span_id: linked_span_id.clone(),
                trace_states: vec!["linkstate".into()],
            }],
            started_at: Timestamp::now_utc().rounded(),
            attributes: vec![],
            kind: PublicSpanKind::Client,
        }),
        denial: None,
    });

    for query in [
        "originstate".to_string(),
        parent_span_id.to_string(),
        linked_trace_id.to_string(),
        linked_span_id.to_string(),
        "linkstate".to_string(),
        "span-started.trace-states:originstate".to_string(),
        format!("span-started.parent-span-id:{parent_span_id}"),
        format!("span-started.links.trace-id:{linked_trace_id}"),
        format!("span-started.links.span-id:{linked_span_id}"),
        "span-started.links.trace-states:linkstate".to_string(),
    ] {
        assert!(
            entry.matches(&CompiledQuery::parse(&query).unwrap()),
            "query: {query}"
        );
    }
}

#[test]
fn matcher_matches_a_log_line_by_the_invocation_that_wrote_it() {
    let writer = crate::model::InvocationId::new();
    let line = |invocation_id| {
        PublicOplogEntry::Log(LogParams {
            timestamp: Timestamp::now_utc().rounded(),
            invocation_id,
            level: LogLevel::Stdout,
            context: String::new(),
            message: "hello".to_string(),
            trace_context: None,
        })
    };
    let query = CompiledQuery::parse(&writer.to_string()).unwrap();

    assert!(line(Some(writer)).matches(&query));
    assert!(!line(Some(crate::model::InvocationId::new())).matches(&query));
    assert!(!line(None).matches(&query));
}

#[test]
fn matcher_matches_all_structured_span_terminal_fields() {
    let span_id = SpanId::from_string("0000000000000001").unwrap();
    let attribute_span_id = SpanId::from_string("0000000000000002").unwrap();
    let entry = PublicOplogEntry::End(EndParams {
        timestamp: Timestamp::now_utc().rounded(),
        start_index: OplogIndex::from_u64(1),
        response: None,
        forced_commit: false,
        span_finished: Some(PublicSpanFinished {
            span_id: span_id.clone(),
            finished_at: Timestamp::now_utc().rounded(),
            outcome: PublicSpanOutcome::Denied,
        }),
        span_attributes: Some(PublicSpanAttributes {
            span_id: attribute_span_id.clone(),
            attributes: vec![],
        }),
    });

    let queries = [
        format!("span-finished.span-id:{span_id}"),
        format!("span-attributes.span-id:{attribute_span_id}"),
    ];
    let unmatched = queries
        .into_iter()
        .filter(|query| !entry.matches(&CompiledQuery::parse(query).unwrap()))
        .collect::<Vec<_>>();
    assert!(unmatched.is_empty(), "unmatched queries: {unmatched:?}");
    assert!(
        !entry
            .matches(&CompiledQuery::parse(&format!("span-attributes.span-id:{span_id}")).unwrap())
    );
    assert!(!entry.matches(
        &CompiledQuery::parse(&format!("span-finished.span-id:{attribute_span_id}")).unwrap()
    ));
}

#[test]
fn matcher_matches_secret_revealed_response_payload() {
    let secret_id = Uuid::parse_str("00000000-0000-0000-0000-000000000123").unwrap();
    let response = HostResponseSecretRevealed {
        secret_id,
        resolved_at: SerializableDateTime {
            seconds: 1_700_000_000,
            nanoseconds: 0,
        },
        result: Ok(crate::model::agent_secret::AgentSecretRevision::INITIAL),
        audit: SecretRevealAudit {
            calling_agent: AgentId::from_parts(7, 5),
            config_key: Some(vec!["db".to_string(), "password".to_string()]),
            timestamp: SerializableDateTime {
                seconds: 1_700_000_001,
                nanoseconds: 0,
            },
        },
    }
    .into_typed_schema_value()
    .expect("secret revealed response must be schema-encodable");

    let entry = PublicOplogEntry::End(EndParams {
        timestamp: Timestamp::now_utc().rounded(),
        start_index: OplogIndex::from_u64(2),
        response: Some(response),
        forced_commit: false,
        span_finished: None,
        span_attributes: None,
    });

    assert!(entry.matches(
        &CompiledQuery::parse("response.secret_id:00000000-0000-0000-0000-000000000123").unwrap()
    ));
    assert!(entry.matches(&CompiledQuery::parse("response.result.ok:0").unwrap()));
    assert!(entry.matches(&CompiledQuery::parse("response.audit.config_key:password").unwrap()));
}

#[test]
fn cancelled_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::Cancelled(CancelledParams {
        timestamp: Timestamp::now_utc().rounded(),
        start_index: crate::base_model::OplogIndex::from_u64(7),
        partial: None,
        span_finished: None,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn agent_invocation_started_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
        ancestors: vec![],
        timestamp: Timestamp::now_utc().rounded(),
        invocation_id: Uuid::from_u128(0x0123456789abcdef_fedcba9876543210).into(),
        invocation: PublicAgentInvocation::AgentMethodInvocation(AgentMethodInvocationParameters {
            invocation_id: Uuid::from_u128(0x0123456789abcdef_fedcba9876543210).into(),
            method_name: "test".to_string(),
            function_input: typed(
                SchemaType::tuple(vec![
                    SchemaType::string(),
                    SchemaType::record(vec![
                        nf("x", SchemaType::s16()),
                        nf("y", SchemaType::s16()),
                    ]),
                ]),
                SchemaValue::Tuple {
                    elements: vec![
                        SchemaValue::String("test".to_string()),
                        SchemaValue::Record {
                            fields: vec![SchemaValue::S16(1), SchemaValue::S16(-1)],
                        },
                    ],
                },
            ),
            trace_id: TraceId::generate(),
            trace_states: vec!["a".to_string(), "b".to_string()],
            invocation_context: vec![vec![PublicSpanData::LocalSpan(PublicLocalSpanData {
                span_id: SpanId::generate(),
                start: Timestamp::now_utc().rounded(),
                parent_id: None,
                linked_context: None,
                attributes: vec![PublicAttribute {
                    key: "a".to_string(),
                    value: PublicAttributeValue::String(StringAttributeValue {
                        value: "b".to_string(),
                    }),
                }],
                inherited: true,
            })]],
            caller: public_sample_caller(),
            parent_invocation: None,
        }),
        wallet_pin: PublicInvocationWalletPin {
            wallet_token: WalletVersionToken {
                wallet_id_hash: [0; 32],
                generation: 0,
            },
            scope_card_id: None,
        },
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);

    // The caller of each principal kind, with and without claims, reads back the same through
    // poem and serde, in both directions.
    for caller in public_callers_of_every_kind() {
        let mut entry = entry.clone();
        let PublicOplogEntry::AgentInvocationStarted(params) = &mut entry else {
            unreachable!()
        };
        let PublicAgentInvocation::AgentMethodInvocation(invocation) = &mut params.invocation
        else {
            unreachable!()
        };
        invocation.caller = caller;

        // The poem form goes through `serde_json::Value`, which writes the claims again. The
        // forms are equal as JSON values, but not as text.
        let as_value = |entry: &PublicOplogEntry| serde_json::to_value(entry).unwrap();
        let poem_json = entry.to_json_string();
        let from_poem: PublicOplogEntry = serde_json::from_str(&poem_json).unwrap();
        assert_eq!(as_value(&entry), as_value(&from_poem));

        let serde_json = serde_json::to_string(&entry).unwrap();
        let from_serde = <PublicOplogEntry as poem_openapi::types::ParseFromJSON>::parse_from_json(
            Some(serde_json::from_str(&serde_json).unwrap()),
        )
        .unwrap();
        assert_eq!(as_value(&entry), as_value(&from_serde));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&poem_json).unwrap(),
            serde_json::from_str::<serde_json::Value>(&serde_json).unwrap()
        );
    }
}

#[test]
fn agent_invocation_finished_serialization_poem_serde_equivalence() {
    use crate::model::component::ComponentRevision;

    let entry = PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
        timestamp: Timestamp::now_utc().rounded(),
        invocation_id: Uuid::from_u128(0x0123456789abcdef_fedcba9876543211).into(),
        result: PublicAgentInvocationResult::AgentMethod(AgentInvocationOutputParameters {
            output: typed(
                SchemaType::r#enum(vec![
                    "red".to_string(),
                    "green".to_string(),
                    "blue".to_string(),
                ]),
                SchemaValue::Enum { case: 1 },
            ),
        }),
        method_name: Some("test".to_string()),
        consumed_fuel: 100,
        component_revision: ComponentRevision::INITIAL,
        awaits_settlement: true,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn suspend_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::Suspend(SuspendParams {
        timestamp: Timestamp::now_utc().rounded(),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn error_serialization_poem_serde_equivalence() {
    use crate::model::oplog::{
        PublicRetryPolicyState, PublicRetryPolicyStateAndThen, PublicRetryPolicyStateCounter,
    };

    for retry_policy_state in [None].into_iter().chain([false, true].map(|on_right| {
        Some(PublicRetryPolicyState::AndThen(
            PublicRetryPolicyStateAndThen {
                left: Box::new(PublicRetryPolicyState::Counter(
                    PublicRetryPolicyStateCounter { count: 3 },
                )),
                right: Box::new(PublicRetryPolicyState::Terminal(Empty {})),
                on_right,
            },
        ))
    })) {
        for (kind, retry_at, retrying_start_index) in [
            (OplogErrorKind::Invocation, None, None),
            (
                OplogErrorKind::Invocation,
                Some(Timestamp::from(1_700)),
                Some(OplogIndex::from_u64(19)),
            ),
            (OplogErrorKind::Recovery, None, None),
        ] {
            let entry = PublicOplogEntry::Error(ErrorParams {
                timestamp: Timestamp::now_utc().rounded(),
                kind,
                invocation_id: Some(Uuid::from_u128(0x0123456789abcdef_fedcba9876543212).into()),
                error: "test".to_string(),
                retry_from: OplogIndex::from_u64(17),
                retry_policy_state: retry_policy_state.clone(),
                retry_at,
                retrying_start_index,
            });
            let serialized = entry.to_json_string();
            let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
            assert_eq!(entry, deserialized);
            assert_eq!(entry.to_json(), Some(serde_json::to_value(&entry).unwrap()));
            let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
                entry.clone().try_into().unwrap();
            assert_eq!(entry, PublicOplogEntry::try_from(proto).unwrap());
        }
    }
}

#[test]
fn agent_invocation_failed_contract_roundtrips() {
    use crate::model::oplog::AgentError;
    use golem_api_grpc::proto::golem::worker::{RawOplogEntry, raw_oplog_entry::Entry};

    let invocation_id = Uuid::from_u128(0x0123456789abcdef_fedcba9876543212).into();
    let entry = OplogEntry::agent_invocation_failed(
        Some(OplogIndex::from_u64(3)),
        invocation_id,
        AgentError::InternalError("method gave up".to_string()),
        OplogIndex::from_u64(17),
        true,
    )
    .rounded();
    assert!(!entry.is_hint());
    assert!(
        OplogEntry::error(
            None,
            OplogErrorKind::Invocation,
            Some(invocation_id),
            AgentError::InternalError("fatal".into()),
            OplogIndex::INITIAL,
            None,
            None,
            None
        )
        .is_hint()
    );
    let proto: RawOplogEntry = entry.clone().try_into().unwrap();
    let Some(Entry::AgentInvocationFailed(parameters)) = &proto.entry else {
        panic!("expected an invocation-failed entry");
    };
    assert_eq!(parameters.start_index, 17);
    assert!(parameters.awaits_settlement);
    assert_eq!(OplogEntry::try_from(proto).unwrap(), entry);
    let bytes = crate::serialization::serialize(&entry).unwrap();
    assert_eq!(
        crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap(),
        entry
    );

    let public = PublicOplogEntry::AgentInvocationFailed(AgentInvocationFailedParams {
        timestamp: entry.timestamp(),
        invocation_id,
        error: "method gave up".into(),
        start_index: OplogIndex::from_u64(17),
        awaits_settlement: true,
    });
    assert_eq!(
        serde_json::from_str::<PublicOplogEntry>(&public.to_json_string()).unwrap(),
        public
    );
    assert_eq!(
        public.to_json(),
        Some(serde_json::to_value(&public).unwrap())
    );
    let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
        public.clone().try_into().unwrap();
    assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), public);
}

#[test]
fn agent_invocation_settled_is_a_hint_and_roundtrips() {
    use golem_api_grpc::proto::golem::worker::{RawOplogEntry, raw_oplog_entry::Entry};

    let invocation_id = Uuid::from_u128(0x0123456789abcdef_fedcba9876543213).into();
    let entry = OplogEntry::agent_invocation_settled(invocation_id, 4242).rounded();
    assert!(entry.is_hint());
    assert_eq!(entry.entity_parent_start_index(), None);

    let bytes = crate::serialization::serialize(&entry).unwrap();
    assert_eq!(
        crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap(),
        entry
    );

    let proto: RawOplogEntry = entry.clone().try_into().unwrap();
    let Some(Entry::AgentInvocationSettled(parameters)) = &proto.entry else {
        panic!("expected an invocation-settled entry");
    };
    assert_eq!(parameters.consumed_fuel, 4242);
    assert_eq!(OplogEntry::try_from(proto).unwrap(), entry);

    let public = PublicOplogEntry::AgentInvocationSettled(AgentInvocationSettledParams {
        timestamp: entry.timestamp(),
        invocation_id,
        consumed_fuel: 4242,
    });
    assert_eq!(
        serde_json::from_str::<PublicOplogEntry>(&public.to_json_string()).unwrap(),
        public
    );
    assert_eq!(
        public.to_json(),
        Some(serde_json::to_value(&public).unwrap())
    );
    let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
        public.clone().try_into().unwrap();
    assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), public);

    let super::OplogEnrichmentEntry::Other(raw) =
        super::OplogEnrichmentEntry::try_from(public).unwrap()
    else {
        panic!("expected non-Create projection");
    };
    assert_eq!(raw, entry);
}

#[test]
fn interrupted_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::Interrupted(InterruptedParams {
        timestamp: Timestamp::now_utc().rounded(),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn interrupted_records_only_its_timestamp() {
    let with_requester = serde_json::json!({
        "type": "Interrupted",
        "timestamp": "2026-12-13T10:00:00.000Z",
        "requester": {
            "original": { "kind": "anonymous" },
            "immediate": { "kind": "anonymous" },
            "tokens": [],
        },
    });
    let entry: PublicOplogEntry = serde_json::from_value(with_requester).unwrap();
    let serialized: serde_json::Value = serde_json::from_str(&entry.to_json_string()).unwrap();
    assert_eq!(
        serialized,
        serde_json::json!({ "type": "Interrupted", "timestamp": "2026-12-13T10:00:00.000Z" })
    );
}

#[test]
fn exited_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::Exited(ExitedParams {
        timestamp: Timestamp::now_utc().rounded(),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn agent_invocation_started_with_initialization_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
        ancestors: vec![],
        timestamp: Timestamp::now_utc().rounded(),
        invocation_id: Uuid::from_u128(0x0123456789abcdef_fedcba9876543210).into(),
        invocation: PublicAgentInvocation::AgentInitialization(AgentInitializationParameters {
            invocation_id: Uuid::from_u128(0x0123456789abcdef_fedcba9876543210).into(),
            constructor_parameters: typed(
                SchemaType::tuple(vec![SchemaType::string()]),
                SchemaValue::Tuple {
                    elements: vec![SchemaValue::String("test".to_string())],
                },
            ),
            trace_id: TraceId::generate(),
            trace_states: vec![],
            invocation_context: vec![vec![PublicSpanData::LocalSpan(PublicLocalSpanData {
                span_id: SpanId::generate(),
                start: Timestamp::now_utc().rounded(),
                parent_id: None,
                linked_context: None,
                attributes: vec![],
                inherited: false,
            })]],
            caller: public_sample_caller(),
            parent_invocation: None,
        }),
        wallet_pin: PublicInvocationWalletPin {
            wallet_token: WalletVersionToken {
                wallet_id_hash: [0; 32],
                generation: 0,
            },
            scope_card_id: None,
        },
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn pending_agent_invocation_with_initialization_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
        ancestors: vec![],
        timestamp: Timestamp::now_utc().rounded(),
        not_before: None,
        invocation: PublicAgentInvocation::AgentInitialization(AgentInitializationParameters {
            invocation_id: Uuid::from_u128(0x0123456789abcdef_fedcba9876543210).into(),
            constructor_parameters: typed(
                SchemaType::tuple(vec![SchemaType::tuple(vec![])]),
                SchemaValue::Tuple {
                    elements: vec![SchemaValue::Tuple { elements: vec![] }],
                },
            ),
            trace_id: TraceId::generate(),
            trace_states: vec![],
            invocation_context: vec![vec![PublicSpanData::LocalSpan(PublicLocalSpanData {
                span_id: SpanId::generate(),
                start: Timestamp::now_utc().rounded(),
                parent_id: None,
                linked_context: None,
                attributes: vec![],
                inherited: false,
            })]],
            caller: public_sample_caller(),
            parent_invocation: None,
        }),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn pending_worker_invocation_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
        ancestors: vec![],
        timestamp: Timestamp::now_utc().rounded(),
        not_before: Some(Timestamp::from(123_456)),
        invocation: PublicAgentInvocation::AgentMethodInvocation(AgentMethodInvocationParameters {
            invocation_id: Uuid::from_u128(0x0123456789abcdef_fedcba9876543210).into(),
            method_name: "test".to_string(),
            function_input: typed(
                SchemaType::tuple(vec![
                    SchemaType::string(),
                    SchemaType::record(vec![
                        nf("x", SchemaType::s16()),
                        nf("y", SchemaType::s16()),
                    ]),
                ]),
                SchemaValue::Tuple {
                    elements: vec![
                        SchemaValue::String("test".to_string()),
                        SchemaValue::Record {
                            fields: vec![SchemaValue::S16(1), SchemaValue::S16(-1)],
                        },
                    ],
                },
            ),
            trace_id: TraceId::generate(),
            trace_states: vec!["a".to_string(), "b".to_string()],
            invocation_context: vec![vec![PublicSpanData::LocalSpan(PublicLocalSpanData {
                span_id: SpanId::generate(),
                start: Timestamp::now_utc().rounded(),
                parent_id: None,
                linked_context: None,
                attributes: vec![PublicAttribute {
                    key: "a".to_string(),
                    value: PublicAttributeValue::String(StringAttributeValue {
                        value: "b".to_string(),
                    }),
                }],
                inherited: true,
            })]],
            caller: public_sample_caller(),
            parent_invocation: None,
        }),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn pending_update_serialization_poem_serde_equivalence_1() {
    use crate::model::component::ComponentRevision;

    let entry = PublicOplogEntry::PendingUpdate(PendingUpdateParams {
        timestamp: Timestamp::now_utc().rounded(),
        target_revision: ComponentRevision::new(1).unwrap(),
        update_attempt_index: OplogIndex::from_u64(7),
        description: PublicUpdateDescription::SnapshotBased(SnapshotBasedUpdateParameters {
            payload: "test".as_bytes().to_vec(),
            mime_type: "application/octet-stream".to_string(),
            filesystem_snapshot: None,
        }),
        requester: public_sample_caller(),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn pending_update_serialization_poem_serde_equivalence_2() {
    use crate::model::component::ComponentRevision;

    let entry = PublicOplogEntry::PendingUpdate(PendingUpdateParams {
        timestamp: Timestamp::now_utc().rounded(),
        target_revision: ComponentRevision::new(1).unwrap(),
        update_attempt_index: OplogIndex::from_u64(7),
        description: PublicUpdateDescription::Automatic(Empty {}),
        requester: public_sample_caller(),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn successful_update_serialization_poem_serde_equivalence() {
    use crate::model::component::ComponentRevision;

    let entry = PublicOplogEntry::SuccessfulUpdate(SuccessfulUpdateParams {
        timestamp: Timestamp::now_utc().rounded(),
        target_revision: ComponentRevision::new(1).unwrap(),
        new_component_size: 100_000_000,
        new_active_plugins: BTreeSet::from_iter(vec![PluginInstallationDescription {
            installation_id: PluginInstallationId::new(),
            installation_name: "test-installation".to_string(),
            plugin_priority: PluginPriority(0),
            plugin_name: "plugin1".to_string(),
            plugin_version: "1".to_string(),
            parameters: BTreeMap::new(),
        }]),
        snapshot_assisted_details: Some(PublicSnapshotAssistedUpdateDetails {
            pending_update_index: OplogIndex::from_u64(5),
            source_component_revision: ComponentRevision::new(1).unwrap(),
            source_revision_start_index: OplogIndex::INITIAL,
            snapshot_index: OplogIndex::from_u64(3),
        }),
        bootstrap: Some(OplogRegion {
            start: OplogIndex::from_u64(11),
            end: OplogIndex::from_u64(17),
        }),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);

    let proto: golem_api_grpc::proto::golem::worker::OplogEntry = entry.clone().try_into().unwrap();
    assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), entry);

    let super::OplogEnrichmentEntry::Other(OplogEntry::SuccessfulUpdate { bootstrap, .. }) =
        super::OplogEnrichmentEntry::try_from(entry).unwrap()
    else {
        panic!("expected a successful update entry");
    };
    assert_eq!(
        bootstrap,
        Some(OplogRegion {
            start: OplogIndex::from_u64(11),
            end: OplogIndex::from_u64(17),
        })
    );
}

#[test]
fn failed_update_serialization_poem_serde_equivalence_1() {
    use crate::model::component::ComponentRevision;

    let entry = PublicOplogEntry::FailedUpdate(FailedUpdateParams {
        timestamp: Timestamp::now_utc().rounded(),
        target_revision: ComponentRevision::new(1).unwrap(),
        details: Some("test".to_string()),
        update_attempt_index: Some(OplogIndex::from_u64(7)),
        snapshot_assisted_details: Some(PublicFailedSnapshotAssistedUpdateDetails {
            pending_update_index: OplogIndex::from_u64(5),
            source_component_revision: ComponentRevision::new(1).unwrap(),
            source_revision_start_index: OplogIndex::INITIAL,
            snapshot_index: OplogIndex::from_u64(3),
        }),
        failure_class: UpdateFailureClass::Divergence,
        divergence: crate::model::oplog::protobuf::tests::replay_divergence_tests::divergences()
            .into_iter()
            .next()
            .map(Box::new),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn failed_update_serialization_poem_serde_equivalence_2() {
    use crate::model::component::ComponentRevision;

    let entry = PublicOplogEntry::FailedUpdate(FailedUpdateParams {
        timestamp: Timestamp::now_utc().rounded(),
        target_revision: ComponentRevision::new(1).unwrap(),
        details: None,
        update_attempt_index: None,
        snapshot_assisted_details: None,
        failure_class: UpdateFailureClass::Other,
        divergence: None,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn failed_update_redacts_the_capabilities_in_the_divergence_requests() {
    use crate::base_model::oplog::replay_divergence_test_values::{
        assert_requests_redacted, divergence_with_nested_capabilities,
    };

    let mut entry = PublicOplogEntry::FailedUpdate(FailedUpdateParams {
        timestamp: Timestamp::now_utc().rounded(),
        target_revision: ComponentRevision::new(1).unwrap(),
        details: None,
        update_attempt_index: Some(OplogIndex::from_u64(7)),
        snapshot_assisted_details: None,
        failure_class: UpdateFailureClass::Divergence,
        divergence: Some(Box::new(divergence_with_nested_capabilities())),
    });

    entry.redact_host_managed_values_for_external();

    let PublicOplogEntry::FailedUpdate(params) = entry else {
        unreachable!()
    };
    assert_requests_redacted(params.divergence.as_ref().unwrap());
}

#[test]
fn grow_memory_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::GrowMemory(GrowMemoryParams {
        timestamp: Timestamp::now_utc().rounded(),
        delta: 100_000_000,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn create_resource_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::CreateResource(CreateResourceParams {
        timestamp: Timestamp::now_utc().rounded(),
        id: AgentResourceId(100),
        name: "test".to_string(),
        owner: "owner".to_string(),
    });

    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn drop_resource_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::DropResource(DropResourceParams {
        timestamp: Timestamp::now_utc().rounded(),
        id: AgentResourceId(100),
        name: "test".to_string(),
        owner: "owner".to_string(),
    });

    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn log_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::Log(LogParams {
        timestamp: Timestamp::now_utc().rounded(),
        invocation_id: Some(crate::model::InvocationId::new()),
        level: LogLevel::Stderr,
        context: "test".to_string(),
        message: "test".to_string(),
        trace_context: None,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn restart_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::Restart(RestartParams {
        timestamp: Timestamp::now_utc().rounded(),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn resumed_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::Resumed(ResumedParams {
        timestamp: Timestamp::now_utc().rounded(),
        requester: None,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn pending_invocation_deadline_raw_and_public_roundtrips() {
    for not_before in [None, Some(Timestamp::from(123_456))] {
        let raw = OplogEntry::PendingAgentInvocation {
            timestamp: Timestamp::from(1_000),
            not_before,
            invocation_id: Uuid::from_u128(0x0123456789abcdef_fedcba9876543213).into(),
            operation: Box::new(crate::model::InvocationRequestOperation::SaveSnapshot),
            payload: OplogPayload::SerializedInline {
                bytes: crate::serialization::serialize(
                    &crate::model::StoredAgentInvocationPayload::SaveSnapshot {
                        caller: Caller::anonymous(),
                    },
                )
                .unwrap(),
                cached: None,
            },
            trace_id: TraceId::generate(),
            trace_states: vec![],
            invocation_context: vec![],
            ancestors: Box::new(sample_ancestors()),
            caller_waits: true,
            creation_record: not_before
                .map(|_| Box::new(crate::base_model::InvocationCreationRecord(vec![1, 0, 255]))),
        };
        assert!(raw.is_hint());
        let bytes = crate::serialization::serialize(&raw).unwrap();
        let decoded: OplogEntry = crate::serialization::deserialize(&bytes).unwrap();
        assert_eq!(raw, decoded);
        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            raw.clone().try_into().unwrap();
        match proto.entry.as_ref().unwrap() {
            golem_api_grpc::proto::golem::worker::raw_oplog_entry::Entry::PendingAgentInvocation(pending) => {
                let id = pending.invocation_id.as_ref().unwrap();
                assert_eq!(id.high_bits, 0x0123456789abcdef);
                assert_eq!(id.low_bits, 0xfedcba9876543213);
            }
            entry => panic!("unexpected raw entry: {entry:?}"),
        }
        let decoded: OplogEntry = proto.try_into().unwrap();
        assert_eq!(raw, decoded);

        let public = PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
            ancestors: sample_ancestors().to_public(),
            timestamp: raw.timestamp(),
            not_before,
            invocation: PublicAgentInvocation::SaveSnapshot(SaveSnapshotParameters {
                caller: public_sample_caller(),
            }),
        });
        let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            public.clone().try_into().unwrap();
        let decoded: PublicOplogEntry = proto.try_into().unwrap();
        assert_eq!(public, decoded);
        let decoded: PublicOplogEntry = serde_json::from_str(&public.to_json_string()).unwrap();
        assert_eq!(public, decoded);
    }
}

fn sample_webhook_request() -> WebhookRequest {
    WebhookRequest {
        method: "POST".to_string(),
        headers: vec![WebhookHeader {
            name: "x-signature".to_string(),
            value: vec![0, 159, 255],
        }],
        body: b"{\"ok\":true}".to_vec(),
    }
}

#[test]
fn webhook_and_promise_entries_raw_and_public_roundtrips() {
    let timestamp = Timestamp::from(1_000);
    let card: StoredCard = test_card(CardId::new()).into();
    let schema = SchemaGraph::anonymous(SchemaType::string());
    let value = typed(
        SchemaType::string(),
        SchemaValue::String("done".to_string()),
    );
    let creator: crate::model::InvocationId = Uuid::from_u128(0x77).into();
    let options = WebhookOptions {
        methods: vec!["POST".to_string(), "PUT".to_string()],
        max_body_bytes: 65_536,
        buffered_count: 16,
    };
    let raw_entries = vec![
        OplogEntry::WebhookCreated {
            timestamp,
            number: 0,
            kind: WebhookKind::OneShot,
            options: Box::new(options.clone()),
            creation_card: Some(Box::new(card.clone())),
        },
        OplogEntry::WebhookCreated {
            timestamp,
            number: 1,
            kind: WebhookKind::Multishot,
            options: Box::new(options.clone()),
            creation_card: None,
        },
        OplogEntry::PromiseCreated {
            timestamp,
            number: 2,
            schema: OplogPayload::SerializedInline {
                bytes: crate::serialization::serialize(&schema).unwrap(),
                cached: None,
            },
            creating_invocation_id: creator,
            creation_card: Some(Box::new(card)),
        },
        OplogEntry::WebhookClosed {
            timestamp,
            number: 1,
        },
        OplogEntry::PromiseCompleted {
            timestamp,
            number: 2,
            value: OplogPayload::SerializedInline {
                bytes: crate::serialization::serialize(&value).unwrap(),
                cached: None,
            },
        },
        OplogEntry::WebhookGate {
            timestamp,
            number: 1,
            open: false,
        },
        OplogEntry::CancelPendingInvocation {
            timestamp,
            invocation_id: creator,
            requester: None,
            removal_reason: Some(PendingInvocationRemovalReason::Failed),
        },
        OplogEntry::CancelPendingInvocation {
            timestamp,
            invocation_id: creator,
            requester: None,
            removal_reason: None,
        },
    ];
    for entry in raw_entries {
        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            entry.clone().try_into().unwrap();
        assert_eq!(OplogEntry::try_from(proto).unwrap(), entry);
        let bytes = crate::serialization::serialize(&entry).unwrap();
        assert_eq!(
            crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap(),
            entry
        );
    }

    let public_entries = vec![
        PublicOplogEntry::WebhookCreated(WebhookCreatedParams {
            timestamp,
            number: 0,
            kind: WebhookKind::OneShot,
            options: options.clone(),
            creation_card_id: Some(CardId::new()),
        }),
        PublicOplogEntry::WebhookCreated(WebhookCreatedParams {
            timestamp,
            number: 1,
            kind: WebhookKind::Multishot,
            options,
            creation_card_id: None,
        }),
        PublicOplogEntry::PromiseCreated(PromiseCreatedParams {
            timestamp,
            number: 2,
            schema,
            creating_invocation_id: creator,
            creation_card_id: None,
        }),
        PublicOplogEntry::WebhookClosed(WebhookClosedParams {
            timestamp,
            number: 1,
        }),
        PublicOplogEntry::PromiseCompleted(PromiseCompletedParams {
            timestamp,
            number: 2,
            value,
        }),
        PublicOplogEntry::WebhookGate(WebhookGateParams {
            timestamp,
            number: 1,
            open: true,
        }),
        PublicOplogEntry::CancelPendingInvocation(CancelPendingInvocationParams {
            timestamp,
            invocation_id: creator,
            requester: None,
            removal_reason: Some(PendingInvocationRemovalReason::Age),
        }),
        PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
            timestamp,
            not_before: None,
            invocation: PublicAgentInvocation::WebhookDelivery(
                crate::model::oplog::WebhookDeliveryParameters {
                    invocation_id: Uuid::from_u128(0x78).into(),
                    webhook_number: 1,
                    accepted_at: Timestamp::from(900),
                    request: sample_webhook_request(),
                    caller: public_sample_caller(),
                },
            ),
            ancestors: vec![],
        }),
    ];
    for entry in public_entries {
        let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            entry.clone().try_into().unwrap();
        assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), entry);
        let decoded: PublicOplogEntry = serde_json::from_str(&entry.to_json_string()).unwrap();
        assert_eq!(decoded, entry);
    }
}

#[test]
fn tool_result_contract_entries_and_references_roundtrip() {
    let timestamp = Timestamp::from(1_000);
    let contract_index = OplogIndex::from_u64(41);
    let no_result = ToolResultContract { result: None };
    let unit = ToolResultContract {
        result: Some(SchemaGraph::anonymous(SchemaType::tuple(vec![]))),
    };
    assert_ne!(no_result.digest().unwrap(), unit.digest().unwrap());

    let mut entries = [&no_result, &unit]
        .map(|contract| OplogEntry::ToolResultContract {
            timestamp,
            digest: contract.digest().unwrap(),
            contract: OplogPayload::SerializedInline {
                bytes: crate::serialization::serialize(contract).unwrap(),
                cached: None,
            },
        })
        .to_vec();
    entries.extend([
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
            tool_contract: Some(Box::new(contract_index)),
            creation_record: None,
        },
        OplogEntry::End {
            timestamp,
            start_index: OplogIndex::from_u64(42),
            response: None,
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
            tool_contract: Some(contract_index),
        },
        OplogEntry::AgentInvocationFinished {
            timestamp,
            invocation_id: Uuid::from_u128(0x79).into(),
            result: FinishedResult::Returned(OplogIndex::from_u64(43)),
            method_name: None,
            consumed_fuel: 0,
            component_revision: ComponentRevision::INITIAL,
            awaits_settlement: false,
            tool_contract: Some(contract_index),
        },
        OplogEntry::StreamSession {
            timestamp,
            entity_parent_start_index: None,
            record: OplogPayload::External {
                payload_id: PayloadId::new(),
                md5_hash: vec![7; 16],
                cached: None,
            },
            summary: None,
            tool_contract: Some(contract_index),
        },
    ]);
    assert_eq!(
        entries
            .iter()
            .map(OplogEntry::tool_contract)
            .collect::<Vec<_>>(),
        [None, None]
            .into_iter()
            .chain([Some(contract_index); 4])
            .collect::<Vec<_>>()
    );
    for entry in entries {
        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            entry.clone().try_into().unwrap();
        assert_eq!(OplogEntry::try_from(proto).unwrap(), entry);
        let bytes = crate::serialization::serialize(&entry).unwrap();
        assert_eq!(
            crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap(),
            entry
        );
    }

    for contract in [no_result, unit] {
        let entry = PublicOplogEntry::ToolResultContract(
            crate::model::oplog::public_oplog_entry::ToolResultContractParams {
                timestamp,
                result: contract.result,
            },
        );
        let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            entry.clone().try_into().unwrap();
        assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), entry);
        let decoded: PublicOplogEntry = serde_json::from_str(&entry.to_json_string()).unwrap();
        assert_eq!(decoded, entry);
    }
}

#[test]
fn request_entries_keep_their_operation_outside_the_payload() {
    use crate::model::InvocationRequestOperation as Op;
    use crate::model::oplog::RawSnapshotData;

    let caller = Caller::anonymous();
    let payloads = vec![
        AgentInvocationPayload::ManualUpdate {
            target_revision: ComponentRevision::new(7).unwrap(),
            requester: caller.clone(),
        },
        AgentInvocationPayload::AgentInitialization {
            input: SchemaValue::Record { fields: vec![] },
            caller: caller.clone(),
            parent_invocation: None,
        },
        AgentInvocationPayload::AgentMethod {
            method_name: "a-removed-method".to_string(),
            input: SchemaValue::Record { fields: vec![] }.try_into().unwrap(),
            allow_streams: false,
            caller: caller.clone(),
            parent_invocation: None,
            scope_card: None,
        },
        AgentInvocationPayload::LoadSnapshot {
            snapshot: RawSnapshotData {
                data: vec![1, 2, 3],
                mime_type: "application/octet-stream".to_string(),
            },
            caller: caller.clone(),
        },
        AgentInvocationPayload::SaveSnapshot {
            caller: caller.clone(),
        },
        AgentInvocationPayload::WebhookDelivery {
            webhook_number: 3,
            accepted_at: Timestamp::from(900),
            request: Box::new(sample_webhook_request()),
            caller: caller.clone(),
        },
    ];
    let operations = payloads
        .iter()
        .map(AgentInvocationPayload::request_operation)
        .collect::<Vec<_>>();
    for (payload, operation) in payloads.into_iter().zip(&operations) {
        let (split, stored) = payload.clone().into_stored();
        assert_eq!(&split, operation);
        let other = operations.iter().find(|other| *other != operation).unwrap();
        assert!(stored.clone().with_operation(other.clone()).is_err());

        let bytes = crate::serialization::serialize(&stored).unwrap();
        let pending = OplogEntry::PendingAgentInvocation {
            timestamp: Timestamp::from(1_000),
            not_before: None,
            invocation_id: Uuid::from_u128(0x11).into(),
            operation: Box::new(split.clone()),
            payload: OplogPayload::SerializedInline {
                bytes: bytes.clone(),
                cached: None,
            },
            trace_id: TraceId::generate(),
            trace_states: vec![],
            invocation_context: vec![],
            ancestors: Default::default(),
            caller_waits: true,
            creation_record: None,
        };
        let decoded: OplogEntry =
            crate::serialization::deserialize(&crate::serialization::serialize(&pending).unwrap())
                .unwrap();
        assert_eq!(decoded, pending);
        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            pending.clone().try_into().unwrap();
        let decoded = OplogEntry::try_from(proto).unwrap();
        assert_eq!(decoded, pending);
        let OplogEntry::PendingAgentInvocation {
            operation,
            payload: OplogPayload::SerializedInline { bytes, .. },
            ..
        } = decoded
        else {
            panic!("expected an inline pending invocation");
        };
        let stored: StoredAgentInvocationPayload =
            crate::serialization::deserialize(&bytes).unwrap();
        assert_eq!(stored.with_operation(*operation).unwrap(), payload);
    }

    let tool = Op::ExternalTool {
        tool_name: crate::model::tool::ToolName::try_from("weather").unwrap(),
        command_path: vec!["forecast".to_string(), "daily".to_string()],
    };
    let proto =
        golem_api_grpc::proto::golem::worker::RawInvocationRequestOperation::from(tool.clone());
    assert_eq!(Op::try_from(proto).unwrap(), tool);
    assert_eq!(
        crate::serialization::deserialize::<Op>(&crate::serialization::serialize(&tool).unwrap())
            .unwrap(),
        tool
    );
}

#[test]
fn invocation_terminals_carry_their_invocation_id_through_raw_roundtrips() {
    use crate::model::oplog::{AgentError, FinishedResult, ReturnedValue};

    let finished = OplogEntry::AgentInvocationFinished {
        timestamp: Timestamp::from(1_000),
        invocation_id: Uuid::from_u128(0x0123456789abcdef_fedcba9876543211).into(),
        result: crate::model::oplog::FinishedResult::Payload(OplogPayload::SerializedInline {
            bytes: crate::serialization::serialize(
                &crate::model::AgentInvocationResult::AgentInitialization,
            )
            .unwrap(),
            cached: None,
        }),
        method_name: None,
        consumed_fuel: 7,
        component_revision: ComponentRevision::INITIAL,
        awaits_settlement: true,
        tool_contract: None,
    };
    let mut referring = finished.clone();
    if let OplogEntry::AgentInvocationFinished { result, .. } = &mut referring {
        *result = FinishedResult::Returned(OplogIndex::from_u64(19));
    }
    let returned = OplogEntry::AgentInvocationReturned {
        timestamp: Timestamp::from(900),
        invocation_id: Uuid::from_u128(0x0123456789abcdef_fedcba9876543211).into(),
        result: OplogPayload::SerializedInline {
            bytes: crate::serialization::serialize(&ReturnedValue {
                value: vec![1, 7, 42],
                stream_bindings: vec![],
            })
            .unwrap(),
            cached: None,
        },
        method_name: Some("stream-result".into()),
        component_revision: ComponentRevision::INITIAL,
    };
    let invocation_error = OplogEntry::Error {
        timestamp: Timestamp::from(2_000),
        entity_parent_start_index: None,
        kind: OplogErrorKind::Invocation,
        invocation_id: Some(Uuid::from_u128(0x0123456789abcdef_fedcba9876543212).into()),
        error: AgentError::TransientError("failed".to_string()),
        retry_from: OplogIndex::from_u64(3),
        retry_policy_state: None,
        retry_at: Some(Timestamp::from(2_500)),
        retrying_start_index: Some(OplogIndex::from_u64(4)),
    };
    let recovery_error = OplogEntry::Error {
        timestamp: Timestamp::from(3_000),
        entity_parent_start_index: None,
        kind: OplogErrorKind::Recovery,
        invocation_id: None,
        error: AgentError::TransientError("recovery".to_string()),
        retry_from: OplogIndex::from_u64(3),
        retry_policy_state: None,
        retry_at: None,
        retrying_start_index: None,
    };

    for entry in [
        returned,
        finished,
        referring,
        invocation_error,
        recovery_error,
    ] {
        let bytes = crate::serialization::serialize(&entry).unwrap();
        let decoded: OplogEntry = crate::serialization::deserialize(&bytes).unwrap();
        assert_eq!(decoded, entry);

        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            entry.clone().try_into().unwrap();
        assert_eq!(OplogEntry::try_from(proto).unwrap(), entry);
    }
}

#[test]
fn raw_recovery_error_naming_an_invocation_is_rejected() {
    use crate::model::oplog::AgentError;

    let malformed = OplogEntry::Error {
        timestamp: Timestamp::from(3_000),
        entity_parent_start_index: None,
        kind: OplogErrorKind::Recovery,
        invocation_id: Some(Uuid::from_u128(0x0123456789abcdef_fedcba9876543214).into()),
        error: AgentError::TransientError("recovery".to_string()),
        retry_from: OplogIndex::from_u64(3),
        retry_policy_state: None,
        retry_at: None,
        retrying_start_index: None,
    };
    let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry = malformed.try_into().unwrap();
    assert!(OplogEntry::try_from(proto).is_err());
}

#[test]
fn public_invocation_terminals_keep_awaits_settlement_in_the_raw_entry() {
    use crate::model::InvocationId;
    use crate::model::oplog::OplogEnrichmentEntry;

    let invocation_id: InvocationId = Uuid::from_u128(0x0123456789abcdef_fedcba9876543213).into();
    for awaits_settlement in [true, false] {
        let finished = PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
            timestamp: Timestamp::from(1_000),
            invocation_id,
            result: PublicAgentInvocationResult::ManualUpdate(Empty {}),
            method_name: None,
            consumed_fuel: 7,
            component_revision: ComponentRevision::INITIAL,
            awaits_settlement,
        });
        let failed = PublicOplogEntry::AgentInvocationFailed(AgentInvocationFailedParams {
            timestamp: Timestamp::from(1_000),
            invocation_id,
            error: "method gave up".into(),
            start_index: OplogIndex::from_u64(17),
            awaits_settlement,
        });
        for public in [finished, failed] {
            let raw = match OplogEnrichmentEntry::try_from(public.clone()).unwrap() {
                OplogEnrichmentEntry::Other(
                    OplogEntry::AgentInvocationFinished {
                        awaits_settlement, ..
                    }
                    | OplogEntry::AgentInvocationFailed {
                        awaits_settlement, ..
                    },
                ) => awaits_settlement,
                entry => panic!("unexpected raw entry {entry:?}"),
            };
            assert_eq!(raw, awaits_settlement, "{public:?}");
        }
    }
}

#[test]
fn invocation_terminals_carry_their_invocation_id_through_public_roundtrips() {
    use golem_schema::IntoTypedSchemaValue;
    let returned = PublicOplogEntry::AgentInvocationReturned(
        crate::model::oplog::public_oplog_entry::AgentInvocationReturnedParams {
            timestamp: Timestamp::from(900),
            invocation_id: Uuid::from_u128(0x0123456789abcdef_fedcba9876543211).into(),
            result: crate::model::oplog::ReturnedValue {
                value: vec![1, 7, 42],
                stream_bindings: vec![],
            }
            .into_typed_schema_value()
            .unwrap(),
            method_name: Some("stream-result".into()),
            component_revision: ComponentRevision::INITIAL,
        },
    );
    let finished = PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
        timestamp: Timestamp::now_utc().rounded(),
        invocation_id: Uuid::from_u128(0x0123456789abcdef_fedcba9876543211).into(),
        result: PublicAgentInvocationResult::ManualUpdate(Empty {}),
        method_name: None,
        consumed_fuel: 7,
        component_revision: ComponentRevision::INITIAL,
        awaits_settlement: true,
    });
    let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
        finished.clone().try_into().unwrap();
    match proto.entry.unwrap() {
        golem_api_grpc::proto::golem::worker::oplog_entry::Entry::AgentInvocationFinished(
            finished,
        ) => {
            let id = finished.invocation_id.unwrap();
            assert_eq!(id.high_bits, 0x0123456789abcdef);
            assert_eq!(id.low_bits, 0xfedcba9876543211);
        }
        entry => panic!("unexpected public entry: {entry:?}"),
    }
    let mut invalid = serde_json::to_value(&finished).unwrap();
    invalid["invocationId"] = serde_json::json!("arbitrary request seed");
    assert!(serde_json::from_value::<PublicOplogEntry>(invalid).is_err());
    let invocation_error = PublicOplogEntry::Error(ErrorParams {
        timestamp: Timestamp::now_utc().rounded(),
        kind: OplogErrorKind::Invocation,
        invocation_id: Some(Uuid::from_u128(0x0123456789abcdef_fedcba9876543212).into()),
        error: "failed".to_string(),
        retry_from: OplogIndex::from_u64(3),
        retry_policy_state: None,
        retry_at: Some(Timestamp::from(2_500)),
        retrying_start_index: Some(OplogIndex::from_u64(4)),
    });
    let recovery_error = PublicOplogEntry::Error(ErrorParams {
        timestamp: Timestamp::now_utc().rounded(),
        kind: OplogErrorKind::Recovery,
        invocation_id: None,
        error: "recovery".to_string(),
        retry_from: OplogIndex::from_u64(3),
        retry_policy_state: None,
        retry_at: None,
        retrying_start_index: None,
    });

    for entry in [returned, finished, invocation_error, recovery_error] {
        let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            entry.clone().try_into().unwrap();
        let decoded: PublicOplogEntry = proto.try_into().unwrap();
        assert_eq!(decoded, entry);
        let decoded: PublicOplogEntry = serde_json::from_str(&entry.to_json_string()).unwrap();
        assert_eq!(decoded, entry);
    }
}

#[test]
fn resumed_raw_and_public_protobuf_roundtrip() {
    let timestamp = Timestamp::now_utc().rounded();

    let raw = OplogEntry::Resumed {
        timestamp,
        requester: None,
    };
    let raw_proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
        raw.clone().try_into().unwrap();
    let raw_roundtrip: OplogEntry = raw_proto.try_into().unwrap();
    assert_eq!(raw, raw_roundtrip);

    let public = PublicOplogEntry::Resumed(ResumedParams {
        timestamp,
        requester: None,
    });
    let public_proto: golem_api_grpc::proto::golem::worker::OplogEntry =
        public.clone().try_into().unwrap();
    let public_roundtrip: PublicOplogEntry = public_proto.try_into().unwrap();
    assert_eq!(public, public_roundtrip);
}

#[test]
fn activate_plugin_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::ActivatePlugin(ActivatePluginParams {
        timestamp: Timestamp::now_utc().rounded(),
        plugin: PluginInstallationDescription {
            installation_id: PluginInstallationId::new(),
            installation_name: "test-installation".to_string(),
            plugin_priority: PluginPriority(1),
            plugin_name: "my-plugin".to_string(),
            plugin_version: "1.0.0".to_string(),
            parameters: BTreeMap::from_iter(vec![("key".to_string(), "value".to_string())]),
        },
        requester: PublicCaller::new(&sample_caller(), ClaimVisibility::Hidden),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn deactivate_plugin_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::DeactivatePlugin(DeactivatePluginParams {
        timestamp: Timestamp::now_utc().rounded(),
        plugin: PluginInstallationDescription {
            installation_id: PluginInstallationId::new(),
            installation_name: "test-installation".to_string(),
            plugin_priority: PluginPriority(2),
            plugin_name: "my-plugin".to_string(),
            plugin_version: "2.0.0".to_string(),
            parameters: BTreeMap::new(),
        },
        requester: PublicCaller::new(&sample_caller(), ClaimVisibility::Hidden),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn revert_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::Revert(RevertParams {
        timestamp: Timestamp::now_utc().rounded(),
        dropped_region: OplogRegion {
            start: OplogIndex::from_u64(5),
            end: OplogIndex::from_u64(10),
        },
        restored_revision: ComponentRevision::new(3).unwrap(),
        requester: PublicCaller::new(&sample_caller(), ClaimVisibility::Hidden),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn cancel_pending_invocation_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::CancelPendingInvocation(CancelPendingInvocationParams {
        timestamp: Timestamp::now_utc().rounded(),
        invocation_id: Uuid::from_u128(0x0123456789abcdef_fedcba9876543215).into(),
        requester: None,
        removal_reason: Some(PendingInvocationRemovalReason::Age),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn begin_remote_transaction_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::BeginRemoteTransaction(BeginRemoteTransactionParams {
        timestamp: Timestamp::now_utc().rounded(),
        transaction_id: TransactionId::new("txn-123".to_string()),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn pre_commit_remote_transaction_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::PreCommitRemoteTransaction(PreCommitRemoteTransactionParams {
        timestamp: Timestamp::now_utc().rounded(),
        begin_index: OplogIndex::from_u64(3),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn pre_rollback_remote_transaction_serialization_poem_serde_equivalence() {
    let entry =
        PublicOplogEntry::PreRollbackRemoteTransaction(PreRollbackRemoteTransactionParams {
            timestamp: Timestamp::now_utc().rounded(),
            begin_index: OplogIndex::from_u64(3),
        });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn committed_remote_transaction_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::CommittedRemoteTransaction(CommittedRemoteTransactionParams {
        timestamp: Timestamp::now_utc().rounded(),
        begin_index: OplogIndex::from_u64(3),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn rolled_back_remote_transaction_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::RolledBackRemoteTransaction(RolledBackRemoteTransactionParams {
        timestamp: Timestamp::now_utc().rounded(),
        begin_index: OplogIndex::from_u64(3),
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn oplog_page_entries_roundtrip_through_serde_and_protobuf() {
    let entry = PublicOplogEntry::Snapshot(SnapshotParams {
        timestamp: Timestamp::now_utc().rounded(),
        data: PublicSnapshotData::Raw(RawSnapshotData {
            data: vec![1, 2, 3, 4],
            mime_type: "application/octet-stream".to_string(),
        }),
        filesystem_snapshot: None,
        bootstrap: None,
    });
    let page_entries = vec![
        PublicOplogPageEntry::Included(PublicOplogEntryWithIndex {
            oplog_index: OplogIndex::from_u64(3),
            attribution: PublicOplogEntryAttribution::agent(),
            entry: entry.clone(),
        }),
        PublicOplogPageEntry::Omitted(OmittedOplogEntry {
            oplog_index: OplogIndex::from_u64(4),
            attribution: PublicOplogEntryAttribution::agent(),
            timestamp: entry.timestamp(),
            entry_type: entry.entry_type().to_string(),
            size: 62_914_560,
            component_revision: ComponentRevision::new(7).unwrap(),
        }),
    ];

    for page_entry in page_entries {
        let json = serde_json::to_string(&page_entry).unwrap();
        assert_eq!(
            serde_json::from_str::<PublicOplogPageEntry>(&json).unwrap(),
            page_entry
        );
        assert_eq!(
            serde_json::from_str::<PublicOplogPageEntry>(&page_entry.to_json_string()).unwrap(),
            page_entry
        );

        let proto: golem_api_grpc::proto::golem::worker::OplogPageEntry =
            page_entry.clone().try_into().unwrap();
        assert_eq!(PublicOplogPageEntry::try_from(proto).unwrap(), page_entry);
    }
}

#[test]
fn public_oplog_entry_type_is_the_serialized_type_tag() {
    let entry = PublicOplogEntry::RolledBackRemoteTransaction(RolledBackRemoteTransactionParams {
        timestamp: Timestamp::now_utc().rounded(),
        begin_index: OplogIndex::from_u64(3),
    });
    let json: serde_json::Value = serde_json::from_str(&entry.to_json_string()).unwrap();
    assert_eq!(json["type"], entry.entry_type());
    assert_eq!(entry.entry_type(), "RolledBackRemoteTransaction");
}

#[test]
fn snapshot_raw_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::Snapshot(SnapshotParams {
        timestamp: Timestamp::now_utc().rounded(),
        data: PublicSnapshotData::Raw(RawSnapshotData {
            data: vec![1, 2, 3, 4],
            mime_type: "application/octet-stream".to_string(),
        }),
        filesystem_snapshot: None,
        bootstrap: None,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn raw_snapshot_protobuf_roundtrip_preserves_active_cards() {
    let card = test_card(CardId::new());
    let active_cards = vec![card.clone().into()];
    let entry = OplogEntry::Snapshot {
        timestamp: Timestamp::now_utc().rounded(),
        data: OplogPayload::Inline(Box::new(vec![1, 2, 3, 4])),
        mime_type: "application/octet-stream".to_string(),
        active_cards,
        wallet_generation: 73,
        filesystem_snapshot: None,
        bootstrap: None,
    };

    let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
        entry.clone().try_into().unwrap();
    let decoded = OplogEntry::try_from(proto).unwrap();
    let bytes = crate::serialization::serialize(&entry).unwrap();
    let binary_decoded = crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap();
    match binary_decoded {
        OplogEntry::Snapshot {
            active_cards,
            wallet_generation,
            ..
        } => {
            assert_eq!(active_cards, vec![card.clone().into()]);
            assert_eq!(wallet_generation, 73);
        }
        other => panic!("expected binary snapshot entry, got {other:?}"),
    }

    match decoded {
        OplogEntry::Snapshot {
            active_cards,
            wallet_generation,
            ..
        } => {
            assert_eq!(active_cards, vec![card.into()]);
            assert_eq!(wallet_generation, 73);
        }
        other => panic!("expected snapshot entry, got {other:?}"),
    }
}

#[test]
fn filesystem_snapshot_name_has_kind_prefix_and_parses_back() {
    let periodic = FilesystemSnapshotName::periodic();
    let update = FilesystemSnapshotName::update();
    assert!(periodic.as_str().starts_with("p-"));
    assert!(update.as_str().starts_with("u-"));
    assert_ne!(FilesystemSnapshotName::periodic(), periodic);
    assert_eq!(
        periodic.as_str().parse::<FilesystemSnapshotName>().unwrap(),
        periodic
    );
    assert_eq!(
        update
            .to_string()
            .parse::<FilesystemSnapshotName>()
            .unwrap(),
        update
    );
    assert!(
        "x-6e3e9a3a-0a2c-4c8e-8a4c-2b1b4a3d5e6f"
            .parse::<FilesystemSnapshotName>()
            .is_err()
    );
    assert!("p-not-a-uuid".parse::<FilesystemSnapshotName>().is_err());
    assert!("".parse::<FilesystemSnapshotName>().is_err());
}

#[test]
fn filesystem_snapshot_name_binary_encoding_matches_plain_string() {
    let name = FilesystemSnapshotName::update();

    let bytes = crate::serialization::serialize(&name).unwrap();
    assert_eq!(
        bytes,
        crate::serialization::serialize(&name.as_str().to_string()).unwrap()
    );
    assert_eq!(
        crate::serialization::deserialize::<FilesystemSnapshotName>(&bytes).unwrap(),
        name
    );
}

#[test]
fn raw_snapshot_with_filesystem_snapshot_roundtrips() {
    let name = FilesystemSnapshotName::periodic();
    let entry = OplogEntry::Snapshot {
        timestamp: Timestamp::now_utc().rounded(),
        data: OplogPayload::Inline(Box::new(vec![1, 2, 3, 4])),
        mime_type: "application/octet-stream".to_string(),
        active_cards: Vec::new(),
        wallet_generation: 1,
        filesystem_snapshot: Some(name.clone()),
        bootstrap: Some(OplogRegion {
            start: OplogIndex::from_u64(3),
            end: OplogIndex::from_u64(7),
        }),
    };
    let expected = (
        Some(name),
        Some(OplogRegion {
            start: OplogIndex::from_u64(3),
            end: OplogIndex::from_u64(7),
        }),
    );

    fn snapshot_fields(
        entry: &OplogEntry,
    ) -> (Option<FilesystemSnapshotName>, Option<OplogRegion>) {
        match entry {
            OplogEntry::Snapshot {
                filesystem_snapshot,
                bootstrap,
                ..
            } => (filesystem_snapshot.clone(), bootstrap.clone()),
            other => panic!("expected snapshot entry, got {other:?}"),
        }
    }

    let bytes = crate::serialization::serialize(&entry).unwrap();
    let binary_decoded = crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap();
    assert_eq!(snapshot_fields(&binary_decoded), expected);

    let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
        entry.clone().try_into().unwrap();
    let decoded = OplogEntry::try_from(proto).unwrap();
    assert_eq!(snapshot_fields(&decoded), expected);
}

#[test]
fn raw_bootstrap_ranges_roundtrip_through_binary_and_protobuf() {
    let bootstrap = Some(OplogRegion {
        start: OplogIndex::from_u64(3),
        end: OplogIndex::from_u64(7),
    });
    let entries = [
        OplogEntry::SuccessfulUpdate {
            timestamp: Timestamp::now_utc().rounded(),
            target_revision: ComponentRevision::new(2).unwrap(),
            new_component_size: 100,
            new_total_linear_memory_size: Some(200),
            new_active_plugins: Default::default(),
            snapshot_assisted_details: None,
            bootstrap: bootstrap.clone(),
        },
        OplogEntry::PendingUpdate {
            timestamp: Timestamp::now_utc().rounded(),
            description: UpdateDescription::SnapshotAssistedAutomatic {
                target_revision: ComponentRevision::new(2).unwrap(),
                source_component_revision: ComponentRevision::new(1).unwrap(),
                source_revision_start_index: OplogIndex::INITIAL,
                snapshot_index: OplogIndex::from_u64(9),
                snapshot_revision: ComponentRevision::new(1).unwrap(),
                filesystem_snapshot: Some(FilesystemSnapshotName::periodic()),
                snapshot_bootstrap: bootstrap,
            },
            update_attempt_index: Some(OplogIndex::from_u64(10)),
            requester: Box::new(sample_caller()),
        },
    ];

    for entry in entries {
        let bytes = crate::serialization::serialize(&entry).unwrap();
        assert_eq!(
            crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap(),
            entry
        );

        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            entry.clone().try_into().unwrap();
        assert_eq!(OplogEntry::try_from(proto).unwrap(), entry);
    }
}

#[test]
fn raw_snapshot_based_update_with_filesystem_snapshot_roundtrips() {
    let name = FilesystemSnapshotName::update();
    let entry = OplogEntry::PendingUpdate {
        timestamp: Timestamp::now_utc().rounded(),
        description: UpdateDescription::SnapshotBased {
            target_revision: ComponentRevision::new(2).unwrap(),
            payload: OplogPayload::Inline(Box::new(vec![9, 8, 7])),
            mime_type: "application/octet-stream".to_string(),
            filesystem_snapshot: Some(name.clone()),
        },
        update_attempt_index: None,
        requester: Box::new(Caller::anonymous()),
    };

    fn update_snapshot_name(entry: &OplogEntry) -> Option<FilesystemSnapshotName> {
        match entry {
            OplogEntry::PendingUpdate {
                description:
                    UpdateDescription::SnapshotBased {
                        filesystem_snapshot,
                        ..
                    },
                ..
            } => filesystem_snapshot.clone(),
            other => panic!("expected snapshot based pending update, got {other:?}"),
        }
    }

    let bytes = crate::serialization::serialize(&entry).unwrap();
    let binary_decoded = crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap();
    assert_eq!(update_snapshot_name(&binary_decoded), Some(name.clone()));

    let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
        entry.clone().try_into().unwrap();
    let decoded = OplogEntry::try_from(proto).unwrap();
    assert_eq!(update_snapshot_name(&decoded), Some(name));
}

#[test]
fn raw_snapshot_confirmed_roundtrips_and_is_a_hint() {
    let name = FilesystemSnapshotName::periodic();
    let entry = OplogEntry::snapshot_confirmed(name.clone()).rounded();
    assert!(entry.is_hint());

    let bytes = crate::serialization::serialize(&entry).unwrap();
    let binary_decoded = crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap();
    assert_eq!(binary_decoded, entry);

    let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
        entry.clone().try_into().unwrap();
    let decoded = OplogEntry::try_from(proto).unwrap();
    assert_eq!(decoded, entry);
    match decoded {
        OplogEntry::SnapshotConfirmed {
            filesystem_snapshot,
            ..
        } => assert_eq!(filesystem_snapshot, name),
        other => panic!("expected snapshot confirmed entry, got {other:?}"),
    }
}

#[test]
fn span_closed_is_a_hint_and_roundtrips() {
    use crate::model::oplog::{SpanFinished, SpanOutcome};

    let timestamp = Timestamp::now_utc().rounded();
    let span_id = SpanId::generate();
    let raw = OplogEntry::SpanClosed {
        timestamp,
        entity_parent_start_index: Some(OplogIndex::from_u64(3)),
        resource_start_index: Some(OplogIndex::from_u64(7)),
        span_finished: SpanFinished {
            span_id: span_id.clone(),
            finished_at: timestamp,
            outcome: SpanOutcome::Cancelled,
        },
    };
    assert!(raw.is_hint());
    assert_eq!(
        raw.entity_parent_start_index(),
        Some(OplogIndex::from_u64(3))
    );

    let bytes = crate::serialization::serialize(&raw).unwrap();
    let decoded = crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap();
    assert_eq!(decoded, raw);
    let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
        raw.clone().try_into().unwrap();
    assert_eq!(OplogEntry::try_from(proto).unwrap(), raw);

    for resource_start_index in [None, Some(OplogIndex::from_u64(7))] {
        let public = PublicOplogEntry::SpanClosed(SpanClosedParams {
            timestamp,
            resource_start_index,
            span_finished: PublicSpanFinished {
                span_id: span_id.clone(),
                finished_at: timestamp,
                outcome: PublicSpanOutcome::Cancelled,
            },
        });
        let json: PublicOplogEntry = serde_json::from_str(&public.to_json_string()).unwrap();
        assert_eq!(json, public);
        let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            public.clone().try_into().unwrap();
        assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), public);
        assert!(public.matches(&CompiledQuery::parse("span-closed").unwrap()));
        let super::OplogEnrichmentEntry::Other(raw) =
            super::OplogEnrichmentEntry::try_from(public).unwrap()
        else {
            panic!("expected non-Create projection");
        };
        match raw {
            OplogEntry::SpanClosed {
                resource_start_index: raw_resource_start_index,
                span_finished,
                ..
            } => {
                assert_eq!(raw_resource_start_index, resource_start_index);
                assert_eq!(span_finished.span_id, span_id);
                assert_eq!(span_finished.outcome, SpanOutcome::Cancelled);
            }
            other => panic!("expected span closed entry, got {other:?}"),
        }
    }
}

#[test]
fn rpc_waiter_entries_are_hints_and_roundtrip() {
    let timestamp = Timestamp::now_utc().rounded();
    let invocation_id = InvocationId::new();
    let waiter_agent_id = AgentId::from_parts(7, 5);
    let waiter_environment_id = EnvironmentId::new();
    let waiter_fingerprint = AgentFingerprint(Uuid::new_v4());
    let cases = [
        (
            OplogEntry::RpcWaiterRegistered {
                timestamp,
                invocation_id,
                waiter_agent_id,
                waiter_environment_id,
                waiter_fingerprint,
            },
            PublicOplogEntry::RpcWaiterRegistered(RpcWaiterRegisteredParams {
                timestamp,
                invocation_id,
                waiter_agent_id,
                waiter_environment_id,
                waiter_fingerprint,
            }),
            "rpc-waiter-registered",
        ),
        (
            OplogEntry::RpcWaitersWoken {
                timestamp,
                invocation_id,
            },
            PublicOplogEntry::RpcWaitersWoken(RpcWaitersWokenParams {
                timestamp,
                invocation_id,
            }),
            "rpc-waiters-woken",
        ),
    ];
    for (raw, public, term) in cases {
        assert!(raw.is_hint());
        assert_eq!(raw.entity_parent_start_index(), None);

        let bytes = crate::serialization::serialize(&raw).unwrap();
        assert_eq!(
            crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap(),
            raw
        );
        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            raw.clone().try_into().unwrap();
        assert_eq!(OplogEntry::try_from(proto).unwrap(), raw);

        let json: PublicOplogEntry = serde_json::from_str(&public.to_json_string()).unwrap();
        assert_eq!(json, public);
        let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            public.clone().try_into().unwrap();
        assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), public);
        assert!(
            public.matches(
                &Query::Term {
                    value: term.to_string(),
                }
                .compile()
                .unwrap()
            )
        );
        assert!(
            public.matches(
                &Query::Term {
                    value: invocation_id.to_string(),
                }
                .compile()
                .unwrap()
            )
        );
        let super::OplogEnrichmentEntry::Other(projected) =
            super::OplogEnrichmentEntry::try_from(public).unwrap()
        else {
            panic!("expected non-Create projection");
        };
        assert_eq!(projected, raw);
    }
}

#[test]
fn filesystem_ordering_point_is_a_hint_and_roundtrips() {
    let timestamp = Timestamp::now_utc().rounded();
    let raw = OplogEntry::FilesystemOrderingPoint {
        timestamp,
        anchor: OplogIndex::from_u64(7),
        point: 3,
    };
    assert!(raw.is_hint());

    let bytes = crate::serialization::serialize(&raw).unwrap();
    let decoded = crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap();
    assert_eq!(decoded, raw);
    let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
        raw.clone().try_into().unwrap();
    assert_eq!(OplogEntry::try_from(proto).unwrap(), raw);

    let public = PublicOplogEntry::FilesystemOrderingPoint(FilesystemOrderingPointParams {
        timestamp,
        anchor: OplogIndex::from_u64(7),
        point: 3,
    });
    let json: PublicOplogEntry = serde_json::from_str(&public.to_json_string()).unwrap();
    assert_eq!(json, public);
    let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
        public.clone().try_into().unwrap();
    assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), public);
    assert!(public.matches(&CompiledQuery::parse("filesystem-ordering-point").unwrap()));
    let super::OplogEnrichmentEntry::Other(projected) =
        super::OplogEnrichmentEntry::try_from(public).unwrap()
    else {
        panic!("expected non-Create projection");
    };
    assert_eq!(projected, raw);
}

#[test]
fn invocation_cancel_entries_are_hints_and_roundtrip() {
    let timestamp = Timestamp::now_utc().rounded();
    let invocation_id = crate::model::InvocationId::new();
    let body = OplogIndex::from_u64(11);
    let cases = [
        (
            OplogEntry::InvocationCancelRequested {
                timestamp,
                invocation_id,
                entity_parent_start_index: Some(body),
            },
            PublicOplogEntry::InvocationCancelRequested(InvocationCancelRequestedParams {
                timestamp,
                invocation_id,
                entity_parent_start_index: Some(body),
            }),
            "invocation-cancel-requested",
            Some(body),
        ),
        (
            OplogEntry::InvocationCancelDelivered {
                timestamp,
                invocation_id,
                entity_parent_start_index: Some(body),
            },
            PublicOplogEntry::InvocationCancelDelivered(InvocationCancelDeliveredParams {
                timestamp,
                invocation_id,
            }),
            "invocation-cancel-delivered",
            Some(body),
        ),
    ];
    for (raw, public, term, entity_parent) in cases {
        assert!(raw.is_hint());
        assert_eq!(raw.entity_parent_start_index(), entity_parent);

        let bytes = crate::serialization::serialize(&raw).unwrap();
        let decoded = crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap();
        assert_eq!(decoded, raw);
        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            raw.clone().try_into().unwrap();
        assert_eq!(OplogEntry::try_from(proto).unwrap(), raw);

        let json: PublicOplogEntry = serde_json::from_str(&public.to_json_string()).unwrap();
        assert_eq!(json, public);
        let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            public.clone().try_into().unwrap();
        assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), public);
        assert!(public.matches(&CompiledQuery::parse(term).unwrap()));
        assert!(public.matches(&CompiledQuery::parse(&invocation_id.to_string()).unwrap()));
    }
}

#[test]
fn public_snapshot_with_filesystem_snapshot_roundtrips() {
    let entry = PublicOplogEntry::Snapshot(SnapshotParams {
        timestamp: Timestamp::now_utc().rounded(),
        data: PublicSnapshotData::Raw(RawSnapshotData {
            data: vec![1, 2, 3],
            mime_type: "application/octet-stream".to_string(),
        }),
        filesystem_snapshot: Some(FilesystemSnapshotName::periodic().into()),
        bootstrap: Some(OplogRegion {
            start: OplogIndex::from_u64(3),
            end: OplogIndex::from_u64(7),
        }),
    });

    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);

    let proto: golem_api_grpc::proto::golem::worker::OplogEntry = entry.clone().try_into().unwrap();
    let decoded = PublicOplogEntry::try_from(proto).unwrap();
    assert_eq!(decoded, entry);

    let super::OplogEnrichmentEntry::Other(raw) =
        super::OplogEnrichmentEntry::try_from(entry.clone()).unwrap()
    else {
        panic!("expected non-Create projection");
    };
    match raw {
        OplogEntry::Snapshot {
            filesystem_snapshot,
            bootstrap,
            ..
        } => {
            let PublicOplogEntry::Snapshot(params) = entry else {
                unreachable!()
            };
            assert_eq!(
                filesystem_snapshot.map(String::from),
                params.filesystem_snapshot
            );
            assert_eq!(bootstrap, params.bootstrap);
        }
        other => panic!("expected snapshot entry, got {other:?}"),
    }
}

#[test]
fn public_snapshot_based_update_with_filesystem_snapshot_roundtrips() {
    let entry = PublicOplogEntry::PendingUpdate(PendingUpdateParams {
        timestamp: Timestamp::now_utc().rounded(),
        target_revision: ComponentRevision::new(1).unwrap(),
        update_attempt_index: OplogIndex::from_u64(7),
        description: PublicUpdateDescription::SnapshotBased(SnapshotBasedUpdateParameters {
            payload: "test".as_bytes().to_vec(),
            mime_type: "application/octet-stream".to_string(),
            filesystem_snapshot: Some(FilesystemSnapshotName::update().into()),
        }),
        requester: public_sample_caller(),
    });

    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);

    let proto: golem_api_grpc::proto::golem::worker::OplogEntry = entry.clone().try_into().unwrap();
    let decoded = PublicOplogEntry::try_from(proto).unwrap();
    assert_eq!(decoded, entry);
}

#[test]
fn public_snapshot_confirmed_roundtrips() {
    let entry = PublicOplogEntry::SnapshotConfirmed(SnapshotConfirmedParams {
        timestamp: Timestamp::now_utc().rounded(),
        filesystem_snapshot: FilesystemSnapshotName::periodic().into(),
    });

    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);

    let proto: golem_api_grpc::proto::golem::worker::OplogEntry = entry.clone().try_into().unwrap();
    let decoded = PublicOplogEntry::try_from(proto).unwrap();
    assert_eq!(decoded, entry);

    let super::OplogEnrichmentEntry::Other(raw) =
        super::OplogEnrichmentEntry::try_from(entry.clone()).unwrap()
    else {
        panic!("expected non-Create projection");
    };
    assert!(raw.is_hint());
    match (raw, entry) {
        (
            OplogEntry::SnapshotConfirmed {
                filesystem_snapshot,
                ..
            },
            PublicOplogEntry::SnapshotConfirmed(params),
        ) => assert_eq!(
            String::from(filesystem_snapshot),
            params.filesystem_snapshot
        ),
        other => panic!("expected snapshot confirmed entry, got {other:?}"),
    }
}

#[test]
fn invocation_wallet_pin_protobuf_roundtrip_and_required_validation() {
    let pinned_card_ids = vec![CardId::new(), CardId::new()];
    let scope_card_id = CardId::new();
    let wallet_token = WalletVersionToken {
        wallet_id_hash: [0x42; 32],
        generation: 73,
    };
    let caller = sample_caller();
    let raw_entry = OplogEntry::AgentInvocationStarted {
        timestamp: Timestamp::now_utc().rounded(),
        invocation_id: Uuid::from_u128(0x0123456789abcdef_fedcba9876543216).into(),
        operation: Box::new(crate::model::InvocationRequestOperation::AgentMethod {
            method_name: "test".to_string(),
        }),
        payload: OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::AgentMethod {
            input: SchemaValue::Record { fields: Vec::new() }
                .try_into()
                .unwrap(),
            allow_streams: false,
            caller: caller.clone(),
            parent_invocation: None,
            scope_card: None,
        })),
        trace_id: TraceId::generate(),
        trace_states: Vec::new(),
        invocation_context: Vec::new(),
        wallet_pin: Box::new(InvocationWalletPin {
            wallet_token: wallet_token.clone(),
            pinned_card_ids: pinned_card_ids.clone(),
            scope_card_id: Some(scope_card_id),
        }),
        ancestors: Box::new(sample_ancestors()),
    };

    let mut raw_proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
        raw_entry.clone().try_into().unwrap();
    match OplogEntry::try_from(raw_proto.clone()).unwrap() {
        OplogEntry::AgentInvocationStarted {
            wallet_pin,
            operation,
            payload,
            ancestors,
            ..
        } => {
            assert_eq!(*ancestors, sample_ancestors());
            let payload = match payload {
                OplogPayload::Inline(payload) => *payload,
                OplogPayload::SerializedInline { bytes, .. } => {
                    crate::serialization::deserialize::<StoredAgentInvocationPayload>(&bytes)
                        .unwrap()
                }
                other => panic!("expected an inline payload, got {other:?}"),
            };
            let AgentInvocationPayload::AgentMethod {
                method_name,
                caller: decoded,
                ..
            } = payload.with_operation(*operation).unwrap()
            else {
                panic!("expected a method payload");
            };
            assert_eq!(decoded, caller);
            assert_eq!(method_name, "test");
            assert_eq!(
                original_claims_json(&decoded),
                original_claims_json(&caller)
            );
            assert_eq!(
                wallet_pin.as_ref(),
                &InvocationWalletPin {
                    wallet_token: wallet_token.clone(),
                    pinned_card_ids: pinned_card_ids.clone(),
                    scope_card_id: Some(scope_card_id),
                }
            );
        }
        other => panic!("expected raw invocation-started entry, got {other:?}"),
    }
    if let Some(
        golem_api_grpc::proto::golem::worker::raw_oplog_entry::Entry::AgentInvocationStarted(
            params,
        ),
    ) = &mut raw_proto.entry
    {
        params.wallet_pin = None;
    } else {
        panic!("expected raw invocation-started protobuf entry");
    }
    assert!(OplogEntry::try_from(raw_proto).is_err());

    let public_entry = PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
        ancestors: vec![],
        timestamp: Timestamp::now_utc().rounded(),
        invocation_id: Uuid::from_u128(1).into(),
        invocation: PublicAgentInvocation::SaveSnapshot(SaveSnapshotParameters {
            caller: public_sample_caller(),
        }),
        wallet_pin: PublicInvocationWalletPin {
            wallet_token,
            scope_card_id: Some(scope_card_id),
        },
    });
    let mut public_proto: golem_api_grpc::proto::golem::worker::OplogEntry =
        public_entry.clone().try_into().unwrap();
    assert_eq!(
        PublicOplogEntry::try_from(public_proto.clone()).unwrap(),
        public_entry
    );
    let mut missing_invocation_id = public_proto.clone();
    if let Some(golem_api_grpc::proto::golem::worker::oplog_entry::Entry::AgentInvocationStarted(
        params,
    )) = &mut missing_invocation_id.entry
    {
        params.invocation_id = None;
    }
    assert!(PublicOplogEntry::try_from(missing_invocation_id).is_err());
    if let Some(golem_api_grpc::proto::golem::worker::oplog_entry::Entry::AgentInvocationStarted(
        params,
    )) = &mut public_proto.entry
    {
        params.wallet_pin = None;
    } else {
        panic!("expected public invocation-started protobuf entry");
    }
    assert!(PublicOplogEntry::try_from(public_proto).is_err());
}

#[test]
fn phase_four_queued_card_event_binary_fixtures_remain_decodable() {
    let card = phase_four_fixture_card();
    let card_id = card.card_id;
    let fixtures = [
        (
            include_bytes!(
                "../../../tests/fixtures/permission-cards/phase4/queued_card_event_install.bin"
            )
            .as_slice(),
            QueuedCardEvent::install(card),
        ),
        (
            include_bytes!(
                "../../../tests/fixtures/permission-cards/phase4/queued_card_event_revoke.bin"
            )
            .as_slice(),
            QueuedCardEvent::revoke(card_id),
        ),
    ];

    for (bytes, expected) in fixtures {
        assert_eq!(
            crate::serialization::deserialize::<QueuedCardEvent>(bytes).unwrap(),
            expected
        );
    }
}

#[test]
fn phase_four_public_queued_card_event_binary_fixtures_remain_decodable() {
    let card_id = phase_four_fixture_card().card_id;
    let fixtures = [
        (
            include_bytes!(
                "../../../tests/fixtures/permission-cards/phase4/public_queued_card_event_install.bin"
            )
            .as_slice(),
            PublicQueuedCardEvent::Install(crate::model::oplog::PublicQueuedCardEventCard {
                card_id,
            }),
        ),
        (
            include_bytes!(
                "../../../tests/fixtures/permission-cards/phase4/public_queued_card_event_revoke.bin"
            )
            .as_slice(),
            PublicQueuedCardEvent::Revoke(crate::model::oplog::PublicQueuedCardEventCard {
                card_id,
            }),
        ),
    ];

    for (bytes, expected) in fixtures {
        assert_eq!(
            crate::serialization::deserialize::<PublicQueuedCardEvent>(bytes).unwrap(),
            expected
        );
    }
}

#[test]
fn phase_five_raw_card_oplog_entries_protobuf_roundtrip() {
    let source_card_id = CardId::new();
    let installed_card_id = CardId::new();
    let source_card = test_card(source_card_id);
    let installed_card = test_card(installed_card_id);
    let transfer_id = Uuid::new_v4();
    let source_holder = CardHolder::Account(AccountCardHolder {
        account_id: Uuid::new_v4(),
    });
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: crate::model::environment::EnvironmentId(Uuid::from_u128(1)),
        agent_id: AgentId::from_parts(7, 6),
    });
    let application_holder = CardHolder::Application(ApplicationCardHolder {
        application_id: Uuid::new_v4(),
    });
    let timestamp = Timestamp::now_utc().rounded();
    let entries = vec![
        OplogEntry::CardInstalled {
            timestamp,
            entity_parent_start_index: None,
            queued_event_index: None,
            card: Box::new(source_card.clone().into()),
            wallet_generation: 1,
        },
        OplogEntry::CardDerived {
            timestamp,
            entity_parent_start_index: None,
            card: Box::new(source_card.clone().into()),
            wallet_generation: 3,
            transfer_id: Some(transfer_id),
        },
        OplogEntry::CardRevoked {
            timestamp,
            entity_parent_start_index: None,
            queued_event_index: OplogIndex::from_u64(1),
            card_id: source_card_id,
            wallet_generation: 4,
        },
        OplogEntry::CardExpired {
            timestamp,
            entity_parent_start_index: None,
            card_id: installed_card_id,
            wallet_generation: 5,
        },
        OplogEntry::CardTransferStarted {
            timestamp,
            entity_parent_start_index: None,
            transfer_id,
            card_id: source_card_id,
            source_holder: source_holder.clone(),
            target_holder: target_holder.clone(),
            source_wallet_generation: 4,
        },
        OplogEntry::CardTransferred {
            timestamp,
            entity_parent_start_index: None,
            transfer_id,
            source_card_id,
            installed_card_id,
            target_holder: target_holder.clone(),
            card: Box::new(installed_card.into()),
            target_wallet_generation: 7,
        },
        OplogEntry::CardRevokedCascade {
            timestamp,
            entity_parent_start_index: None,
            revoked_card_ids: vec![source_card_id, installed_card_id],
            affected_wallets: vec![source_holder.clone(), target_holder.clone()],
            local_wallet_generation: 8,
        },
        OplogEntry::CardTransferConfirmed {
            timestamp,
            entity_parent_start_index: None,
            transfer_id,
            source_card_id,
            installed_card_id,
            target_holder: target_holder.clone(),
        },
        OplogEntry::CardEventQueued {
            timestamp,
            entity_parent_start_index: None,
            event: Box::new(QueuedCardEvent::transfer_started(
                transfer_id,
                source_card,
                application_holder,
            )),
        },
        OplogEntry::CardTransferStarted {
            timestamp,
            entity_parent_start_index: None,
            transfer_id: Uuid::new_v4(),
            card_id: installed_card_id,
            source_holder,
            target_holder,
            source_wallet_generation: 9,
        },
    ];

    for entry in entries {
        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            entry.clone().try_into().unwrap();
        assert_eq!(OplogEntry::try_from(proto).unwrap(), entry);

        let bytes = crate::serialization::serialize(&entry).unwrap();
        assert_eq!(
            crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap(),
            entry
        );
    }
}

#[test]
fn phase_five_public_card_oplog_entries_protobuf_roundtrip() {
    let card_id = CardId::new();
    let installed_card_id = CardId::new();
    let transfer_id = Uuid::new_v4();
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: crate::model::environment::EnvironmentId(Uuid::from_u128(1)),
        agent_id: AgentId::from_parts(7, 7),
    });
    let timestamp = Timestamp::now_utc().rounded();
    let entries = vec![
        PublicOplogEntry::CardInstalled(CardInstalledParams {
            timestamp,
            queued_event_index: None,
            card_id,
            wallet_generation: 1,
        }),
        PublicOplogEntry::CardDerived(CardDerivedParams {
            timestamp,
            card_id,
            parent_ids: vec![CardId::new(), CardId::new()],
            wallet_generation: 3,
        }),
        PublicOplogEntry::CardRevoked(CardRevokedParams {
            timestamp,
            queued_event_index: OplogIndex::from_u64(1),
            card_id,
            wallet_generation: 4,
        }),
        PublicOplogEntry::CardExpired(CardExpiredParams {
            timestamp,
            card_id: installed_card_id,
            wallet_generation: 5,
        }),
        PublicOplogEntry::CardTransferStarted(CardTransferStartedParams {
            timestamp,
            transfer_id,
            card_id,
            target_holder: target_holder.clone(),
            source_wallet_generation: 4,
        }),
        PublicOplogEntry::CardTransferred(CardTransferredParams {
            timestamp,
            transfer_id,
            source_card_id: card_id,
            installed_card_id,
            target_holder: target_holder.clone(),
            target_wallet_generation: 7,
        }),
        PublicOplogEntry::CardRevokedCascade(CardRevokedCascadeParams {
            timestamp,
            revoked_card_ids: vec![card_id, installed_card_id],
            local_wallet_generation: 8,
        }),
        PublicOplogEntry::CardTransferConfirmed(CardTransferConfirmedParams {
            timestamp,
            transfer_id,
            source_card_id: card_id,
            installed_card_id,
            target_holder,
        }),
        PublicOplogEntry::CardEventQueued(
            crate::model::oplog::public_oplog_entry::CardEventQueuedParams {
                timestamp,
                event: PublicQueuedCardEvent::TransferStarted(
                    crate::model::oplog::PublicQueuedCardEventTransfer {
                        transfer_id,
                        card_id,
                        target_holder: CardHolder::Application(ApplicationCardHolder {
                            application_id: Uuid::new_v4(),
                        }),
                    },
                ),
            },
        ),
    ];

    for entry in entries {
        let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            entry.clone().try_into().unwrap();
        assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), entry);

        let json = serde_json::to_string(&entry).unwrap();
        assert_eq!(
            serde_json::from_str::<PublicOplogEntry>(&json).unwrap(),
            entry
        );
    }
}

#[test]
fn snapshot_json_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::Snapshot(SnapshotParams {
        timestamp: Timestamp::now_utc().rounded(),
        data: PublicSnapshotData::Json(JsonSnapshotData {
            data: serde_json::json!({"key": "value", "count": 42}),
        }),
        filesystem_snapshot: None,
        bootstrap: None,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn snapshot_multipart_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::Snapshot(SnapshotParams {
        timestamp: Timestamp::now_utc().rounded(),
        data: PublicSnapshotData::Multipart(MultipartSnapshotData {
            mime_type: "multipart/mixed; boundary=test-boundary".to_string(),
            parts: vec![
                MultipartSnapshotPart {
                    name: "state".to_string(),
                    content_type: "application/json".to_string(),
                    data: MultipartPartData::Json(JsonSnapshotData {
                        data: serde_json::json!({"version": 1, "properties": {"counter": 42}}),
                    }),
                },
                MultipartSnapshotPart {
                    name: "db:main".to_string(),
                    content_type: "application/x-sqlite3".to_string(),
                    data: MultipartPartData::Raw(RawSnapshotData {
                        data: vec![0x53, 0x51, 0x4C, 0x69, 0x74, 0x65],
                        mime_type: "application/x-sqlite3".to_string(),
                    }),
                },
            ],
        }),
        filesystem_snapshot: None,
        bootstrap: None,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn set_retry_policy_serialization_poem_serde_equivalence() {
    use crate::model::oplog::PublicNamedRetryPolicy;
    use crate::model::retry_policy::{NamedRetryPolicy, Predicate, PredicateValue, RetryPolicy};

    let named_policy = NamedRetryPolicy {
        name: "http-transient".to_string(),
        priority: 10,
        predicate: Predicate::PropEq {
            property: "error-type".to_string(),
            value: PredicateValue::Text("transient".to_string()),
        },
        policy: RetryPolicy::CountBox {
            max_retries: 3,
            inner: Box::new(RetryPolicy::Exponential {
                base_delay: std::time::Duration::from_secs(1),
                factor: 2.0,
            }),
        },
    };
    let entry = PublicOplogEntry::SetRetryPolicy(SetRetryPolicyParams {
        timestamp: Timestamp::now_utc().rounded(),
        policy: PublicNamedRetryPolicy::from(named_policy),
        invocation_id: None,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

#[test]
fn remove_retry_policy_serialization_poem_serde_equivalence() {
    let entry = PublicOplogEntry::RemoveRetryPolicy(RemoveRetryPolicyParams {
        timestamp: Timestamp::now_utc().rounded(),
        name: "http-transient".to_string(),
        invocation_id: None,
    });
    let serialized = entry.to_json_string();
    let deserialized: PublicOplogEntry = serde_json::from_str(&serialized).unwrap();
    assert_eq!(entry, deserialized);
}

mod scope_projection {
    use crate::model::card::CardId;
    use crate::model::component::ComponentRevision;
    use crate::model::invocation_context::SpanId;
    use crate::model::oplog::host_functions::HostFunctionName;
    use crate::model::oplog::raw_types::PayloadId;
    use crate::model::oplog::{
        AgentError, AttributeMap, DurableFunctionType, LogLevel, OplogEntry, OplogErrorKind,
        OplogPayload, OplogScopeProjection,
    };
    use crate::model::regions::OplogRegion;
    use crate::model::{OplogIndex, Timestamp, TransactionId};
    use std::collections::BTreeMap;
    use test_r::test;
    use uuid::Uuid;

    fn idx(i: u64) -> OplogIndex {
        OplogIndex::from_u64(i)
    }

    fn start(parent: Option<u64>, durable_function_type: DurableFunctionType) -> OplogEntry {
        OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: parent.map(idx),
            function_name: HostFunctionName::Custom("test".to_string()),
            invocation_id: None,
            observational_owner: None,
            request: None,
            durable_function_type,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        }
    }

    fn end(start: u64) -> OplogEntry {
        OplogEntry::End {
            timestamp: Timestamp::now_utc(),
            start_index: idx(start),
            response: None,
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
            tool_contract: None,
        }
    }

    #[test]
    fn scope_projection_selects_only_transitive_call_tree_entries() {
        let entries = vec![
            (10, start(None, DurableFunctionType::WriteLocal)),
            (11, start(None, DurableFunctionType::WriteLocal)),
            (12, start(Some(10), DurableFunctionType::ReadLocal)),
            (13, start(Some(12), DurableFunctionType::ReadLocal)),
            (14, start(Some(11), DurableFunctionType::ReadLocal)),
            (15, end(13)),
            (16, end(14)),
            (17, end(12)),
            (18, end(10)),
        ];
        let mut projection = OplogScopeProjection::new(idx(10));

        let projected = entries
            .iter()
            .filter_map(|(index, entry)| projection.includes(idx(*index), entry).then_some(*index))
            .collect::<Vec<_>>();

        assert_eq!(projected, vec![10, 12, 13, 15, 17, 18]);
    }

    #[test]
    fn scope_projection_uses_entity_anchor_instead_of_retry_grouping() {
        let entries = [
            (10, start(None, DurableFunctionType::WriteLocal)),
            (
                11,
                OplogEntry::error(
                    Some(idx(10)),
                    OplogErrorKind::Invocation,
                    Some(Uuid::from_u128(0x0123456789abcdef_fedcba9876543210).into()),
                    AgentError::TransientError("entity-owned".to_string()),
                    idx(99),
                    None,
                    None,
                    None,
                ),
            ),
            (
                12,
                OplogEntry::error(
                    None,
                    OplogErrorKind::Invocation,
                    Some(Uuid::from_u128(0x0123456789abcdef_fedcba9876543210).into()),
                    AgentError::TransientError("agent-owned".to_string()),
                    idx(10),
                    None,
                    None,
                    None,
                ),
            ),
            (
                13,
                OplogEntry::remove_retry_policy(Some(idx(10)), None, "policy".to_string()),
            ),
            (
                14,
                OplogEntry::remove_retry_policy(None, None, "policy".to_string()),
            ),
            (
                15,
                OplogEntry::CardExpired {
                    timestamp: Timestamp::now_utc(),
                    entity_parent_start_index: Some(idx(10)),
                    card_id: CardId::new(),
                    wallet_generation: 1,
                },
            ),
            (
                16,
                OplogEntry::StreamSession {
                    timestamp: Timestamp::now_utc(),
                    entity_parent_start_index: Some(idx(10)),
                    summary: None,
                    record: OplogPayload::External {
                        payload_id: PayloadId::new(),
                        md5_hash: vec![0; 16],
                        cached: None,
                    },
                    tool_contract: None,
                },
            ),
        ];
        let mut projection = OplogScopeProjection::new(idx(10));

        let projected = entries
            .iter()
            .filter_map(|(index, entry)| projection.includes(idx(*index), entry).then_some(*index))
            .collect::<Vec<_>>();

        assert_eq!(projected, vec![10, 11, 13, 15, 16]);
    }

    #[test]
    fn scope_projection_includes_attributed_logs_spans_and_transaction_markers() {
        use crate::model::invocation_context::TraceId;
        use crate::model::oplog::{SpanFinished, SpanKind, SpanOutcome, SpanStarted};

        let span_id = SpanId::generate();
        let mut span_start = start(Some(10), DurableFunctionType::ReadLocal);
        if let OplogEntry::Start { span_started, .. } = &mut span_start {
            *span_started = Some(Box::new(SpanStarted {
                span_id: span_id.clone(),
                trace_id: TraceId::generate(),
                trace_states: Vec::new(),
                parent_span_id: None,
                links: Vec::new(),
                started_at: Timestamp::now_utc(),
                attributes: AttributeMap(BTreeMap::new()),
                kind: SpanKind::Internal,
            }));
        }
        let entries = vec![
            (10, start(None, DurableFunctionType::WriteLocal)),
            (
                11,
                OplogEntry::Log {
                    timestamp: Timestamp::now_utc(),
                    invocation: None,
                    parent_start_index: Some(idx(10)),
                    level: LogLevel::Info,
                    context: "entity".to_string(),
                    message: "included".to_string(),
                    trace_context: None,
                },
            ),
            (
                12,
                OplogEntry::Log {
                    timestamp: Timestamp::now_utc(),
                    invocation: None,
                    parent_start_index: None,
                    level: LogLevel::Info,
                    context: "owner".to_string(),
                    message: "excluded".to_string(),
                    trace_context: None,
                },
            ),
            (13, span_start),
            (
                14,
                OplogEntry::end(
                    idx(13),
                    None,
                    false,
                    Some(SpanFinished {
                        span_id,
                        finished_at: Timestamp::now_utc(),
                        outcome: SpanOutcome::Completed,
                    }),
                    None,
                    None,
                ),
            ),
            (15, start(Some(10), DurableFunctionType::WriteRemote)),
            (
                16,
                OplogEntry::BeginRemoteTransaction {
                    timestamp: Timestamp::now_utc(),
                    transaction_id: TransactionId::new("entity-tx".to_string()),
                    original_begin_index: idx(15),
                },
            ),
            (
                17,
                OplogEntry::PreCommitRemoteTransaction {
                    timestamp: Timestamp::now_utc(),
                    begin_index: idx(15),
                },
            ),
            (
                18,
                OplogEntry::CommittedRemoteTransaction {
                    timestamp: Timestamp::now_utc(),
                    begin_index: idx(15),
                },
            ),
            (19, end(15)),
            (
                20,
                OplogEntry::CompletionDiscarded {
                    timestamp: Timestamp::now_utc(),
                    start_index: idx(10),
                },
            ),
        ];
        let mut projection = OplogScopeProjection::new(idx(10));

        let projected = entries
            .iter()
            .filter_map(|(index, entry)| projection.includes(idx(*index), entry).then_some(*index))
            .collect::<Vec<_>>();

        assert_eq!(projected, vec![10, 11, 13, 14, 15, 16, 17, 18, 19, 20]);
    }

    #[test]
    fn scope_projection_includes_retried_transaction_begin_marker() {
        let entries = [
            (10, start(None, DurableFunctionType::WriteRemote)),
            (
                11,
                OplogEntry::BeginRemoteTransaction {
                    timestamp: Timestamp::now_utc(),
                    transaction_id: TransactionId::new("initial".to_string()),
                    original_begin_index: idx(10),
                },
            ),
            (
                12,
                OplogEntry::revert(
                    OplogRegion {
                        start: idx(11),
                        end: idx(11),
                    },
                    ComponentRevision::INITIAL,
                    Box::new(crate::base_model::caller::Caller::anonymous()),
                ),
            ),
            (
                13,
                OplogEntry::BeginRemoteTransaction {
                    timestamp: Timestamp::now_utc(),
                    transaction_id: TransactionId::new("retry".to_string()),
                    original_begin_index: idx(10),
                },
            ),
        ];
        let mut projection = OplogScopeProjection::new(idx(10));

        let projected = entries
            .iter()
            .filter_map(|(index, entry)| projection.includes(idx(*index), entry).then_some(*index))
            .collect::<Vec<_>>();

        assert_eq!(projected, vec![10, 11, 13]);
    }

    #[test]
    fn scope_projection_excludes_adjacent_foreign_retried_transaction_begin_marker() {
        let entries = [
            (10, start(None, DurableFunctionType::WriteLocal)),
            (11, start(Some(10), DurableFunctionType::WriteRemote)),
            (
                12,
                OplogEntry::BeginRemoteTransaction {
                    timestamp: Timestamp::now_utc(),
                    transaction_id: TransactionId::new("foreign-retry".to_string()),
                    original_begin_index: idx(20),
                },
            ),
        ];
        let mut projection = OplogScopeProjection::new(idx(10));

        let projected = entries
            .iter()
            .filter_map(|(index, entry)| projection.includes(idx(*index), entry).then_some(*index))
            .collect::<Vec<_>>();

        assert_eq!(projected, vec![10, 11]);
    }

    #[test]
    fn stream_hints_are_revision_neutral_and_excluded_from_scope_projection() {
        macro_rules! external_payload {
            () => {
                OplogPayload::External {
                    payload_id: PayloadId::new(),
                    md5_hash: vec![0; 16],
                    cached: None,
                }
            };
        }
        let entries = [
            OplogEntry::StreamRegistered {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                summary: None,
                record: external_payload!(),
            },
            OplogEntry::StreamItems {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                summary: None,
                record: external_payload!(),
            },
            OplogEntry::StreamTerminal {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                summary: None,
                record: external_payload!(),
            },
            OplogEntry::StreamSession {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                summary: None,
                record: external_payload!(),
                tool_contract: None,
            },
        ];
        let root = idx(10);
        let mut projection = OplogScopeProjection::new(root);
        assert!(projection.includes(root, &start(None, DurableFunctionType::WriteLocal)));

        for (offset, entry) in entries.iter().enumerate() {
            assert_eq!(entry.specifies_component_revision(), None);
            assert!(!projection.includes(idx(11 + offset as u64), entry));
        }
    }
}

/// The serialized bytes of a filesystem snapshot name and a successful update record that holds it.
const NAME_BYTES: &str =
    "034c702d30303030303030302d303030302d343030302d383030302d303030303030303030303031";
const RECORD_BYTES: &str = "0300000000000000000700000000000000020000000000000005014c702d30303030303030302d303030302d343030302d383030302d3030303030303030303030310000";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect()
}

#[test]
fn a_filesystem_snapshot_name_keeps_its_serialized_bytes() {
    let name = "p-00000000-0000-4000-8000-000000000001"
        .parse::<FilesystemSnapshotName>()
        .unwrap();
    let record = crate::model::SuccessfulUpdateRecord {
        timestamp: crate::model::Timestamp::from(7),
        target_revision: ComponentRevision::new(2).unwrap(),
        oplog_index: crate::model::OplogIndex::from_u64(5),
        filesystem_snapshot: Some(name.clone()),
        pending_update: None,
        snapshot_assisted_details: None,
    };
    let entry = OplogEntry::PendingUpdate {
        timestamp: crate::model::Timestamp::from(7),
        description: crate::model::oplog::UpdateDescription::SnapshotBased {
            target_revision: ComponentRevision::new(2).unwrap(),
            payload: crate::model::oplog::OplogPayload::Inline(Box::new(vec![1, 2, 3])),
            mime_type: "application/octet-stream".to_string(),
            filesystem_snapshot: Some(name.clone()),
        },
        update_attempt_index: None,
        requester: Box::new(Caller::anonymous()),
    };
    let written = [
        hex(&crate::serialization::serialize(&name).unwrap()),
        hex(&crate::serialization::serialize(&record).unwrap()),
    ];

    assert_eq!(written, [NAME_BYTES, RECORD_BYTES]);
    assert_eq!(
        crate::serialization::deserialize::<FilesystemSnapshotName>(&unhex(NAME_BYTES)).unwrap(),
        name
    );
    assert_eq!(
        crate::serialization::deserialize::<crate::model::SuccessfulUpdateRecord>(&unhex(
            RECORD_BYTES
        ))
        .unwrap(),
        record
    );
    let entry_bytes = crate::serialization::serialize(&entry).unwrap();
    assert_eq!(
        crate::serialization::serialize(
            &crate::serialization::deserialize::<OplogEntry>(&entry_bytes).unwrap()
        )
        .unwrap(),
        entry_bytes
    );
}

#[test]
fn a_cloned_filesystem_snapshot_name_shares_its_text() {
    let name = FilesystemSnapshotName::periodic();
    let clone = name.clone();

    assert!(std::ptr::eq(
        name.as_str().as_ptr(),
        clone.as_str().as_ptr()
    ));
}

/// The public form of the sample caller (a user at the root, an agent as the immediate caller,
/// and two tokens), without claims.
fn public_sample_caller() -> PublicCaller {
    PublicCaller::new(&sample_caller(), ClaimVisibility::Hidden)
}

/// Public callers with each principal kind in each role, with and without claims.
fn public_callers_of_every_kind() -> Vec<PublicCaller> {
    let mut callers = Vec::new();
    for principal in every_principal() {
        for claims in [ClaimVisibility::Hidden, ClaimVisibility::Shown] {
            callers.push(PublicCaller::new(&Caller::entry(principal.clone()), claims));
            callers.push(PublicCaller::new(
                &Caller {
                    original: user_principal(),
                    immediate: principal.clone(),
                    tokens: sample_caller().tokens,
                },
                claims,
            ));
        }
    }
    callers
}

/// One public invocation of each kind that has a caller.
fn public_invocations_with_caller(caller: PublicCaller) -> Vec<PublicAgentInvocation> {
    vec![
        PublicAgentInvocation::AgentInitialization(AgentInitializationParameters {
            invocation_id: Uuid::from_u128(0x1).into(),
            constructor_parameters: typed(
                SchemaType::tuple(vec![SchemaType::string()]),
                SchemaValue::Tuple {
                    elements: vec![SchemaValue::String("init".to_string())],
                },
            ),
            trace_id: TraceId::generate(),
            trace_states: vec![],
            invocation_context: vec![vec![]],
            caller: caller.clone(),
            parent_invocation: None,
        }),
        PublicAgentInvocation::AgentMethodInvocation(AgentMethodInvocationParameters {
            invocation_id: Uuid::from_u128(0x2).into(),
            method_name: "method".to_string(),
            function_input: typed(
                SchemaType::tuple(vec![SchemaType::string()]),
                SchemaValue::Tuple {
                    elements: vec![SchemaValue::String("input".to_string())],
                },
            ),
            trace_id: TraceId::generate(),
            trace_states: vec![],
            invocation_context: vec![vec![]],
            caller: caller.clone(),
            parent_invocation: None,
        }),
        PublicAgentInvocation::ExternalTool(
            crate::model::oplog::ExternalToolInvocationParameters {
                invocation_id: Uuid::from_u128(0x3).into(),
                tool_name: "grep".to_string(),
                command_path: vec!["search".to_string()],
                input: typed(
                    SchemaType::tuple(vec![SchemaType::string()]),
                    SchemaValue::Tuple {
                        elements: vec![SchemaValue::String("pattern".to_string())],
                    },
                ),
                trace_id: TraceId::generate(),
                trace_states: vec![],
                invocation_context: vec![vec![]],
                caller: caller.clone(),
                parent_invocation: None,
            },
        ),
        PublicAgentInvocation::SaveSnapshot(SaveSnapshotParameters {
            caller: caller.clone(),
        }),
        PublicAgentInvocation::LoadSnapshot(crate::model::oplog::LoadSnapshotParameters {
            snapshot: PublicSnapshotData::Raw(RawSnapshotData {
                data: vec![1, 2, 3],
                mime_type: "application/octet-stream".to_string(),
            }),
            caller: caller.clone(),
        }),
        PublicAgentInvocation::ProcessOplogEntries(
            crate::model::oplog::ProcessOplogEntriesParameters {
                invocation_id: Uuid::from_u128(0x4).into(),
                caller,
            },
        ),
    ]
}

/// A search for the ID of an invocation finds the acceptance and the start of the invocation, for
/// each kind of invocation that has an ID, and not those of an invocation with another ID.
#[test]
fn the_acceptance_and_the_start_of_an_invocation_match_its_id() {
    let other = CompiledQuery::parse(&format!("\"{}\"", Uuid::from_u128(0x99))).unwrap();
    for invocation in public_invocations_with_caller(public_sample_caller()) {
        let id = match &invocation {
            PublicAgentInvocation::AgentInitialization(params) => params.invocation_id,
            PublicAgentInvocation::AgentMethodInvocation(params) => params.invocation_id,
            PublicAgentInvocation::ExternalTool(params) => params.invocation_id,
            PublicAgentInvocation::ProcessOplogEntries(params) => params.invocation_id,
            _ => continue,
        };
        let query = CompiledQuery::parse(&format!("\"{}\"", id.0)).unwrap();
        let accepted = PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
            timestamp: Timestamp::from(1),
            not_before: None,
            invocation: invocation.clone(),
            ancestors: vec![],
        });
        let started = PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
            timestamp: Timestamp::from(2),
            invocation_id: id,
            invocation,
            wallet_pin: PublicInvocationWalletPin {
                wallet_token: WalletVersionToken {
                    wallet_id_hash: [0; 32],
                    generation: 0,
                },
                scope_card_id: None,
            },
            ancestors: vec![],
        });
        for entry in [accepted, started] {
            assert!(entry.matches(&query), "{entry:?}");
            assert!(!entry.matches(&other), "{entry:?}");
        }
    }
}

#[test]
fn public_invocation_caller_round_trips_protobuf() {
    for caller in public_callers_of_every_kind() {
        for invocation in public_invocations_with_caller(caller.clone()) {
            assert_eq!(invocation.caller(), Some(&caller));
            let proto: golem_api_grpc::proto::golem::worker::PublicAgentInvocation =
                invocation.clone().try_into().unwrap();
            let decoded = PublicAgentInvocation::try_from(proto).unwrap();
            assert_eq!(decoded, invocation);
        }
    }

    // A caller without an original principal, or an invocation without a caller, does not decode.
    let invocation = public_invocations_with_caller(public_sample_caller())
        .into_iter()
        .nth(1)
        .unwrap();
    let proto: golem_api_grpc::proto::golem::worker::PublicAgentInvocation =
        invocation.try_into().unwrap();
    let mut without_original = proto.clone();
    let mut without_caller = proto;
    match (
        without_original.invocation.as_mut().unwrap(),
        without_caller.invocation.as_mut().unwrap(),
    ) {
        (
            golem_api_grpc::proto::golem::worker::public_agent_invocation::Invocation::AgentMethod(
                with_caller,
            ),
            golem_api_grpc::proto::golem::worker::public_agent_invocation::Invocation::AgentMethod(
                without,
            ),
        ) => {
            with_caller.caller.as_mut().unwrap().original = None;
            without.caller = None;
        }
        other => panic!("unexpected protobuf invocation: {other:?}"),
    }
    assert!(PublicAgentInvocation::try_from(without_original).is_err());
    assert!(PublicAgentInvocation::try_from(without_caller).is_err());
}

/// The claim sets that a `serde_json::Value` cannot keep: a number beyond `f64`, a nesting depth
/// beyond the limit of 128, and an integer that an `f64` rounds.
fn claim_sets_beyond_serde_json_value() -> Vec<String> {
    vec![
        r#"{"sub":"bob","n":1e400}"#.to_string(),
        format!(
            r#"{{"sub":"bob","deep":{}1{}}}"#,
            "[".repeat(130),
            "]".repeat(130)
        ),
        r#"{"sub":"bob","n":18446744073709551617}"#.to_string(),
        r#"{"sub":"bob","org_id":123456789012345678901234567890,"score":0.12345678901234567890123}"#
            .to_string(),
        r#"{"zeta":1,"alpha":2,"sub":"bob"}"#.to_string(),
    ]
}

fn started_entry_with_caller(caller: PublicCaller) -> PublicOplogEntry {
    PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
        ancestors: vec![],
        timestamp: Timestamp::from(2_000),
        invocation_id: Uuid::from_u128(1).into(),
        invocation: public_invocations_with_caller(caller)
            .into_iter()
            .nth(1)
            .unwrap(),
        wallet_pin: PublicInvocationWalletPin {
            wallet_token: WalletVersionToken {
                wallet_id_hash: [0; 32],
                generation: 0,
            },
            scope_card_id: None,
        },
    })
}

/// The public form shows the claims exactly as Golem received them, as a JSON object. It does so
/// in the public model, in the JSON text of the REST response, and across protobuf.
#[test]
fn public_entry_shows_the_original_claims_text_everywhere() {
    for claims_text in claim_sets_beyond_serde_json_value() {
        let user = Principal::User(UserPrincipal {
            pair: Pair::new("https://idp.example/", "user-1"),
            claims: Claims::from_json(claims_text.clone()).unwrap(),
            authenticated_at: Timestamp::from(1_000),
        });
        let caller = PublicCaller::new(&Caller::entry(user), ClaimVisibility::Shown);

        // The public model.
        let PublicPrincipal::User(public_user) = &caller.original else {
            panic!("expected a user");
        };
        assert_eq!(
            public_user.claims.as_ref().map(PublicClaims::as_json),
            Some(claims_text.as_str())
        );

        // The JSON text of the REST response.
        let entry = started_entry_with_caller(caller);
        let json = serde_json::to_string(&entry).unwrap();
        let expected = format!(r#""claims":{claims_text}"#);
        assert!(
            json.contains(&expected),
            "the JSON must hold {expected}, but it is {json}"
        );

        // Protobuf, with a real encode and decode in between.
        let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            entry.clone().try_into().unwrap();
        let bytes = prost::Message::encode_to_vec(&proto);
        let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            prost::Message::decode(bytes.as_slice()).unwrap();
        let back = PublicOplogEntry::try_from(proto).unwrap();
        assert_eq!(back, entry);
        assert!(
            serde_json::to_string(&back).unwrap().contains(&expected),
            "the claims text changed in protobuf"
        );
    }
}

/// A reader decodes an entry from its JSON text, through the internally tagged enums that hold
/// the claims.
#[test]
fn public_entry_with_claims_decodes_from_json_text() {
    let user = Principal::User(UserPrincipal {
        pair: Pair::new("https://idp.example/", "user-1"),
        claims: Claims::from_json(r#"{"groups":["a"],"sub":"bob"}"#.to_string()).unwrap(),
        authenticated_at: Timestamp::from(1_000),
    });
    let caller = PublicCaller::new(&Caller::entry(user), ClaimVisibility::Shown);
    let entry = started_entry_with_caller(caller);
    let json = serde_json::to_string(&entry).unwrap();
    let decoded: PublicOplogEntry = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, entry);
}

/// The protobuf decoder refuses claims text that is not one valid JSON object.
#[test]
fn protobuf_refuses_claims_text_that_is_not_a_json_object() {
    let user = Principal::User(UserPrincipal {
        pair: Pair::new("https://idp.example/", "user-1"),
        claims: Claims::from_json(r#"{"sub":"bob"}"#.to_string()).unwrap(),
        authenticated_at: Timestamp::from(1_000),
    });
    let caller = PublicCaller::new(&Caller::entry(user), ClaimVisibility::Shown);
    let PublicPrincipal::User(public_user) = caller.original else {
        panic!("expected a user");
    };
    let valid = golem_api_grpc::proto::golem::component::PublicUserPrincipal::from(public_user);
    assert!(PublicUserPrincipal::try_from(valid.clone()).is_ok());
    for text in [
        "\"{}\"",
        "\"x\"",
        "[1]",
        "1",
        "null",
        "{",
        "",
        r#"{"a":1,"a":2}"#,
    ] {
        let mut bad = valid.clone();
        bad.claims = Some(text.to_string());
        assert!(PublicUserPrincipal::try_from(bad).is_err(), "{text}");
    }
}

/// A container that holds the value in a buffer before it reads it, as a derived tagged or
/// untagged enum does, reads the claims as a JSON object.
#[test]
fn public_claims_are_read_through_a_buffer() {
    #[derive(Debug, serde::Deserialize)]
    #[serde(untagged)]
    enum Buffered {
        User { claims: PublicClaims },
    }

    let Buffered::User { claims } =
        serde_json::from_str(r#"{"claims":{"sub":"bob","groups":["a","b"],"level":3}}"#).unwrap();
    assert_eq!(
        claims.to_value().unwrap(),
        serde_json::json!({"sub": "bob", "groups": ["a", "b"], "level": 3})
    );
}

/// Two claim sets are equal when they are the same JSON object: the order of the members and the
/// spelling of a number do not count. So an entry is equal to its own JSON round trip, also when
/// the reader writes the claims in another spelling.
#[test]
fn public_claims_are_equal_as_json_objects() {
    let claims = |text: &str| PublicClaims::from_json(text.to_string()).unwrap();
    let recorded = claims(r#"{"sub":"bob","n":1e3,"nested":{"list":[1,2.50],"flag":true}}"#);
    assert_eq!(
        recorded,
        claims(r#"{"nested":{"flag":true,"list":[1,2.5]},"n":1000.0,"sub":"bob"}"#)
    );
    assert_ne!(
        recorded,
        claims(r#"{"sub":"bob","n":1e3,"nested":{"list":[1,2.51],"flag":true}}"#)
    );
    assert_ne!(recorded, claims(r#"{"sub":"bob"}"#));
    // The order of the items of an array counts.
    assert_ne!(claims(r#"{"list":[1,2]}"#), claims(r#"{"list":[2,1]}"#));

    // A claim set that a JSON value cannot hold is equal only to the same text.
    let beyond = claims(r#"{"sub":"bob","n":1e400}"#);
    assert_eq!(beyond, claims(r#"{"sub":"bob","n":1e400}"#));
    assert_ne!(beyond, claims(r#"{"n":1e400,"sub":"bob"}"#));

    // An entry is equal to what a reader gets from its JSON text.
    let user = Principal::User(UserPrincipal {
        pair: Pair::new("https://idp.example/", "user-1"),
        claims: Claims::from_json(r#"{"sub":"bob","n":1e3,"list":[1,2.50]}"#.to_string()).unwrap(),
        authenticated_at: Timestamp::from(1_000),
    });
    let entry = started_entry_with_caller(PublicCaller::new(
        &Caller::entry(user),
        ClaimVisibility::Shown,
    ));
    let read: PublicOplogEntry =
        serde_json::from_str(&serde_json::to_string(&entry).unwrap()).unwrap();
    assert_eq!(read, entry);
}

/// Claims on the wire must be one JSON object.
#[test]
fn public_claims_refuse_anything_but_a_json_object() {
    for text in ["[1]", "\"x\"", "1", "null", "{", ""] {
        assert!(PublicClaims::from_json(text.to_string()).is_err(), "{text}");
    }
    assert!(serde_json::from_str::<PublicClaims>("[1]").is_err());
    assert!(serde_json::from_str::<PublicClaims>("\"{}\"").is_err());
}

#[test]
fn oplog_search_matches_the_caller_pair_but_never_claims() {
    let bob = Principal::User(UserPrincipal {
        pair: Pair::new("http://test-idp.com", "bob"),
        claims: Claims::from_json(
            r#"{"sub":"bob","email":"secretmarker@mail.example","groups":["auditors"]}"#
                .to_string(),
        )
        .unwrap(),
        authenticated_at: Timestamp::from(1_000),
    });
    for claims in [ClaimVisibility::Hidden, ClaimVisibility::Shown] {
        let caller = PublicCaller::new(&Caller::entry(bob.clone()), claims);
        let started = PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
            ancestors: vec![],
            timestamp: Timestamp::from(2_000),
            invocation_id: Uuid::from_u128(1).into(),
            invocation: public_invocations_with_caller(caller.clone())
                .into_iter()
                .nth(1)
                .unwrap(),
            wallet_pin: PublicInvocationWalletPin {
                wallet_token: WalletVersionToken {
                    wallet_id_hash: [0; 32],
                    generation: 0,
                },
                scope_card_id: None,
            },
        });
        let pending = PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
            ancestors: vec![],
            timestamp: Timestamp::from(2_000),
            not_before: None,
            invocation: public_invocations_with_caller(caller)
                .into_iter()
                .nth(2)
                .unwrap(),
        });
        for entry in [&started, &pending] {
            for query in [
                "bob",
                "idp",
                "user",
                "caller:bob",
                "original:bob",
                "immediate:user",
                "caller.original:bob",
                "caller.immediate:idp",
            ] {
                assert!(
                    entry.matches(&CompiledQuery::parse(query).unwrap()),
                    "{query} must match {entry:?}"
                );
            }
            for query in [
                "secretmarker",
                "auditors",
                "caller:secretmarker",
                "claims:auditors",
                "caller:alice",
                "caller:account",
            ] {
                assert!(
                    !entry.matches(&CompiledQuery::parse(query).unwrap()),
                    "{query} must not match {entry:?}"
                );
            }
        }
    }
}

#[test]
fn oplog_include_claims_reads_and_writes_as_claims() {
    use crate::model::oplog::OplogInclude;
    assert_eq!(OplogInclude::Claims.to_string(), "claims");
    assert_eq!(
        serde_json::to_string(&OplogInclude::Claims).unwrap(),
        "\"claims\""
    );
    assert_eq!(
        serde_json::from_str::<OplogInclude>("\"claims\"").unwrap(),
        OplogInclude::Claims
    );
}

fn requester_of(entry: &OplogEntry) -> &Caller {
    match entry {
        OplogEntry::PendingUpdate { requester, .. } => requester.as_ref(),
        other => panic!("expected a pending update, got {other:?}"),
    }
}

/// The requester of a raw `PendingUpdate` keeps both roles, the tokens and the exact claims
/// through the binary codec and the raw protobuf. Its public form keeps both roles through JSON,
/// poem and the public protobuf, with claims only when they are shown.
#[test]
fn pending_update_round_trips_the_requester() {
    use golem_api_grpc::proto::golem::worker::{
        OplogEntry as PublicProtoEntry, RawOplogEntry, oplog_entry, raw_oplog_entry,
    };

    let requester = sample_caller();
    let entry = OplogEntry::PendingUpdate {
        timestamp: Timestamp::now_utc().rounded(),
        description: UpdateDescription::Automatic {
            target_revision: ComponentRevision::new(2).unwrap(),
        },
        update_attempt_index: Some(OplogIndex::from_u64(4)),
        requester: Box::new(requester.clone()),
    };

    let bytes = crate::serialization::serialize(&entry).unwrap();
    let binary = crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap();
    assert_eq!(requester_of(&binary), &requester);
    assert_eq!(
        original_claims_json(requester_of(&binary)),
        original_claims_json(&requester)
    );

    let proto: RawOplogEntry = entry.clone().try_into().unwrap();
    let decoded = OplogEntry::try_from(proto.clone()).unwrap();
    assert_eq!(requester_of(&decoded), &requester);
    assert_eq!(
        original_claims_json(requester_of(&decoded)),
        original_claims_json(&requester)
    );
    assert_eq!(decoded, entry);

    // A raw protobuf entry without a requester does not decode.
    let mut without = proto;
    match without.entry.as_mut() {
        Some(raw_oplog_entry::Entry::PendingUpdate(params)) => params.requester = None,
        other => panic!("expected a raw pending update, got {other:?}"),
    }
    assert!(OplogEntry::try_from(without).is_err());

    for claims in [ClaimVisibility::Hidden, ClaimVisibility::Shown] {
        let public_requester = PublicCaller::new(&requester, claims);
        assert_eq!(
            public_requester.original.claims().is_some(),
            claims.is_shown()
        );
        let public = PublicOplogEntry::PendingUpdate(PendingUpdateParams {
            timestamp: Timestamp::now_utc().rounded(),
            target_revision: ComponentRevision::new(2).unwrap(),
            description: PublicUpdateDescription::Automatic(Empty {}),
            update_attempt_index: OplogIndex::from_u64(4),
            requester: public_requester.clone(),
        });

        // The poem JSON form writes the claims through a `serde_json::Value`, which does not keep
        // their text. The oplog endpoints write with serde, so the poem form reads back only
        // without claims.
        if !claims.is_shown() {
            assert_eq!(
                serde_json::from_str::<PublicOplogEntry>(&public.to_json_string()).unwrap(),
                public
            );
        }
        assert_eq!(
            serde_json::from_str::<PublicOplogEntry>(&serde_json::to_string(&public).unwrap())
                .unwrap(),
            public
        );

        let proto: PublicProtoEntry = public.clone().try_into().unwrap();
        assert_eq!(PublicOplogEntry::try_from(proto.clone()).unwrap(), public);

        let mut without = proto;
        match without.entry.as_mut() {
            Some(oplog_entry::Entry::PendingUpdate(params)) => params.requester = None,
            other => panic!("expected a public pending update, got {other:?}"),
        }
        assert!(PublicOplogEntry::try_from(without).is_err());
    }
}

/// The public form of a queued manual update keeps its requester through JSON and the public
/// protobuf. The requester is not the invocation's caller.
#[test]
fn public_manual_update_round_trips_the_requester() {
    use golem_api_grpc::proto::golem::worker::public_agent_invocation::Invocation;

    for requester in public_callers_of_every_kind() {
        let invocation =
            PublicAgentInvocation::ManualUpdate(crate::model::oplog::ManualUpdateParameters {
                target_revision: ComponentRevision::new(3).unwrap(),
                requester: requester.clone(),
            });
        assert_eq!(invocation.caller(), None);

        let entry = PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
            ancestors: vec![],
            timestamp: Timestamp::now_utc().rounded(),
            not_before: None,
            invocation: invocation.clone(),
        });
        assert_eq!(
            serde_json::from_str::<PublicOplogEntry>(&serde_json::to_string(&entry).unwrap())
                .unwrap(),
            entry
        );

        let proto: golem_api_grpc::proto::golem::worker::PublicAgentInvocation =
            invocation.clone().try_into().unwrap();
        assert_eq!(
            PublicAgentInvocation::try_from(proto.clone()).unwrap(),
            invocation
        );

        let mut without = proto;
        match without.invocation.as_mut() {
            Some(Invocation::ManualUpdate(params)) => params.requester = None,
            other => panic!("expected a manual update, got {other:?}"),
        }
        assert!(PublicAgentInvocation::try_from(without).is_err());
    }
}

/// An oplog search finds an update by the kind and the pair of either role of its requester,
/// under `requester`, `original` and `immediate`, never by its claims and never as a caller.
#[test]
fn oplog_search_matches_the_requester_pair_but_never_claims() {
    let bob = Principal::User(UserPrincipal {
        pair: Pair::new("http://test-idp.com", "bob"),
        claims: Claims::from_json(
            r#"{"sub":"bob","email":"secretmarker@mail.example","groups":["auditors"]}"#
                .to_string(),
        )
        .unwrap(),
        authenticated_at: Timestamp::from(1_000),
    });
    for claims in [ClaimVisibility::Hidden, ClaimVisibility::Shown] {
        let requester = PublicCaller::new(&Caller::entry(bob.clone()), claims);
        let pending_update = PublicOplogEntry::PendingUpdate(PendingUpdateParams {
            timestamp: Timestamp::from(2_000),
            target_revision: ComponentRevision::new(3).unwrap(),
            description: PublicUpdateDescription::Automatic(Empty {}),
            update_attempt_index: OplogIndex::from_u64(4),
            requester: requester.clone(),
        });
        let queued_manual_update =
            PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
                ancestors: vec![],
                timestamp: Timestamp::from(2_000),
                not_before: None,
                invocation: PublicAgentInvocation::ManualUpdate(
                    crate::model::oplog::ManualUpdateParameters {
                        target_revision: ComponentRevision::new(3).unwrap(),
                        requester,
                    },
                ),
            });
        for entry in [&pending_update, &queued_manual_update] {
            for query in [
                "bob",
                "idp",
                "user",
                "requester:bob",
                "original:bob",
                "immediate:user",
                "requester.original:bob",
                "requester.immediate:idp",
            ] {
                assert!(
                    entry.matches(&CompiledQuery::parse(query).unwrap()),
                    "{query} must match {entry:?}"
                );
            }
            for query in [
                "secretmarker",
                "auditors",
                "requester:secretmarker",
                "claims:auditors",
                "requester:alice",
                "requester:account",
                "caller:bob",
            ] {
                assert!(
                    !entry.matches(&CompiledQuery::parse(query).unwrap()),
                    "{query} must not match {entry:?}"
                );
            }
        }
    }
}

fn plugin_description() -> PluginInstallationDescription {
    PluginInstallationDescription {
        installation_id: PluginInstallationId(Uuid::from_u128(0x91)),
        installation_name: "my-installation".to_string(),
        plugin_priority: PluginPriority(1),
        plugin_name: "my-plugin".to_string(),
        plugin_version: "1.0.0".to_string(),
        parameters: BTreeMap::new(),
    }
}

/// Every raw entry that records the requester of a control: the effects `Resumed`,
/// `CancelPendingInvocation`, `Revert`, `ActivatePlugin` and `DeactivatePlugin`, and the hints
/// `SimulatedCrash` and `ResumeRequested`.
fn raw_control_records(requester: &Caller) -> Vec<OplogEntry> {
    let timestamp = Timestamp::from(3_000);
    let requester = Box::new(requester.clone());
    vec![
        OplogEntry::Resumed {
            timestamp,
            requester: Some(requester.clone()),
        },
        OplogEntry::CancelPendingInvocation {
            timestamp,
            invocation_id: Uuid::from_u128(0xc1).into(),
            requester: Some(requester.clone()),
            removal_reason: None,
        },
        OplogEntry::SimulatedCrash {
            timestamp,
            requester: requester.clone(),
        },
        OplogEntry::ResumeRequested {
            timestamp,
            requester: requester.clone(),
        },
        OplogEntry::Revert {
            timestamp,
            dropped_region: OplogRegion {
                start: OplogIndex::from_u64(5),
                end: OplogIndex::from_u64(9),
            },
            restored_revision: ComponentRevision::new(4).unwrap(),
            requester: requester.clone(),
        },
        OplogEntry::ActivatePlugin {
            timestamp,
            installation_id: plugin_description().installation_id,
            requester: requester.clone(),
        },
        OplogEntry::DeactivatePlugin {
            timestamp,
            installation_id: plugin_description().installation_id,
            requester,
        },
    ]
}

/// The public forms of [`raw_control_records`].
fn public_control_records(requester: &PublicCaller) -> Vec<PublicOplogEntry> {
    let timestamp = Timestamp::from(3_000);
    vec![
        PublicOplogEntry::Resumed(ResumedParams {
            timestamp,
            requester: Some(requester.clone()),
        }),
        PublicOplogEntry::CancelPendingInvocation(CancelPendingInvocationParams {
            timestamp,
            invocation_id: Uuid::from_u128(0xc1).into(),
            requester: Some(requester.clone()),
            removal_reason: None,
        }),
        PublicOplogEntry::SimulatedCrash(SimulatedCrashParams {
            timestamp,
            requester: requester.clone(),
        }),
        PublicOplogEntry::ResumeRequested(ResumeRequestedParams {
            timestamp,
            requester: requester.clone(),
        }),
        PublicOplogEntry::Revert(RevertParams {
            timestamp,
            dropped_region: OplogRegion {
                start: OplogIndex::from_u64(5),
                end: OplogIndex::from_u64(9),
            },
            restored_revision: ComponentRevision::new(4).unwrap(),
            requester: requester.clone(),
        }),
        PublicOplogEntry::ActivatePlugin(ActivatePluginParams {
            timestamp,
            plugin: plugin_description(),
            requester: requester.clone(),
        }),
        PublicOplogEntry::DeactivatePlugin(DeactivatePluginParams {
            timestamp,
            plugin: plugin_description(),
            requester: requester.clone(),
        }),
    ]
}

/// The records of internal effects, which have no requester.
fn raw_internal_records() -> Vec<OplogEntry> {
    let timestamp = Timestamp::from(3_000);
    vec![
        OplogEntry::Resumed {
            timestamp,
            requester: None,
        },
        OplogEntry::CancelPendingInvocation {
            timestamp,
            invocation_id: Uuid::from_u128(0xc1).into(),
            requester: None,
            removal_reason: None,
        },
    ]
}

/// The public forms of [`raw_internal_records`].
fn public_internal_records() -> Vec<PublicOplogEntry> {
    let timestamp = Timestamp::from(3_000);
    vec![
        PublicOplogEntry::Resumed(ResumedParams {
            timestamp,
            requester: None,
        }),
        PublicOplogEntry::CancelPendingInvocation(CancelPendingInvocationParams {
            timestamp,
            invocation_id: Uuid::from_u128(0xc1).into(),
            requester: None,
            removal_reason: None,
        }),
    ]
}

fn control_requester_of(entry: &OplogEntry) -> &Caller {
    match entry {
        OplogEntry::Resumed {
            requester: Some(requester),
            ..
        }
        | OplogEntry::CancelPendingInvocation {
            requester: Some(requester),
            ..
        }
        | OplogEntry::SimulatedCrash { requester, .. }
        | OplogEntry::ResumeRequested { requester, .. }
        | OplogEntry::Revert { requester, .. }
        | OplogEntry::ActivatePlugin { requester, .. }
        | OplogEntry::DeactivatePlugin { requester, .. } => requester.as_ref(),
        other => panic!("expected a control record, got {other:?}"),
    }
}

/// Whether the requester of `entry` is optional: absent for an internal effect.
fn has_optional_requester(entry: &OplogEntry) -> bool {
    matches!(
        entry,
        OplogEntry::Resumed { .. } | OplogEntry::CancelPendingInvocation { .. }
    )
}

/// The records of a control keep their requester (both roles, the tokens and the exact claims)
/// and their parameters through the binary codec and the raw protobuf, and their public forms
/// through JSON and the public protobuf, with claims only when they are shown. A protobuf
/// message without its requester decodes as an internal effect when the requester is optional,
/// and does not decode otherwise. The records of internal effects keep having no requester.
#[test]
fn control_records_round_trip_the_requester() {
    use golem_api_grpc::proto::golem::worker::{
        OplogEntry as PublicProtoEntry, RawOplogEntry, oplog_entry, raw_oplog_entry,
    };

    let requester = sample_caller();
    assert!(!requester.original.equals(&requester.immediate));
    for (entry, internal) in raw_control_records(&requester).into_iter().zip(
        raw_internal_records()
            .into_iter()
            .map(Some)
            .chain(std::iter::repeat(None)),
    ) {
        let bytes = crate::serialization::serialize(&entry).unwrap();
        let binary = crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap();
        assert_eq!(binary, entry);
        assert_eq!(control_requester_of(&binary), &requester);
        assert_eq!(
            original_claims_json(control_requester_of(&binary)),
            original_claims_json(&requester)
        );

        let proto: RawOplogEntry = entry.clone().try_into().unwrap();
        let decoded = OplogEntry::try_from(proto.clone()).unwrap();
        assert_eq!(decoded, entry);
        assert_eq!(
            original_claims_json(control_requester_of(&decoded)),
            original_claims_json(&requester)
        );

        let mut without = proto;
        match without.entry.as_mut() {
            Some(raw_oplog_entry::Entry::Resumed(params)) => params.requester = None,
            Some(raw_oplog_entry::Entry::CancelPendingInvocation(params)) => {
                params.requester = None
            }
            Some(raw_oplog_entry::Entry::SimulatedCrash(params)) => params.requester = None,
            Some(raw_oplog_entry::Entry::ResumeRequested(params)) => params.requester = None,
            Some(raw_oplog_entry::Entry::Revert(params)) => params.requester = None,
            Some(raw_oplog_entry::Entry::ActivatePlugin(params)) => params.requester = None,
            Some(raw_oplog_entry::Entry::DeactivatePlugin(params)) => params.requester = None,
            other => panic!("expected a raw control record, got {other:?}"),
        }
        if has_optional_requester(&entry) {
            assert_eq!(OplogEntry::try_from(without).unwrap(), internal.unwrap());
        } else {
            assert!(OplogEntry::try_from(without).is_err(), "{entry:?}");
        }
    }
    for internal in raw_internal_records() {
        let bytes = crate::serialization::serialize(&internal).unwrap();
        assert_eq!(
            crate::serialization::deserialize::<OplogEntry>(&bytes).unwrap(),
            internal
        );
        let proto: RawOplogEntry = internal.clone().try_into().unwrap();
        assert_eq!(OplogEntry::try_from(proto).unwrap(), internal);
    }

    for claims in [ClaimVisibility::Hidden, ClaimVisibility::Shown] {
        let public_requester = PublicCaller::new(&requester, claims);
        assert_eq!(
            public_requester.original.claims().is_some(),
            claims.is_shown()
        );
        for public in public_control_records(&public_requester)
            .into_iter()
            .chain(public_internal_records())
        {
            if !claims.is_shown() {
                assert_eq!(
                    serde_json::from_str::<PublicOplogEntry>(&public.to_json_string()).unwrap(),
                    public
                );
            }
            assert_eq!(
                serde_json::from_str::<PublicOplogEntry>(&serde_json::to_string(&public).unwrap())
                    .unwrap(),
                public
            );

            let proto: PublicProtoEntry = public.clone().try_into().unwrap();
            assert_eq!(PublicOplogEntry::try_from(proto.clone()).unwrap(), public);

            let mut without = proto;
            let required = match without.entry.as_mut() {
                Some(oplog_entry::Entry::Resumed(params)) => {
                    params.requester = None;
                    false
                }
                Some(oplog_entry::Entry::CancelInvocation(params)) => {
                    params.requester = None;
                    false
                }
                Some(oplog_entry::Entry::SimulatedCrash(params)) => {
                    params.requester = None;
                    true
                }
                Some(oplog_entry::Entry::ResumeRequested(params)) => {
                    params.requester = None;
                    true
                }
                Some(oplog_entry::Entry::Revert(params)) => {
                    params.requester = None;
                    true
                }
                Some(oplog_entry::Entry::ActivatePlugin(params)) => {
                    params.requester = None;
                    true
                }
                Some(oplog_entry::Entry::DeactivatePlugin(params)) => {
                    params.requester = None;
                    true
                }
                other => panic!("expected a public control record, got {other:?}"),
            };
            assert_eq!(
                PublicOplogEntry::try_from(without).is_err(),
                required,
                "{public:?}"
            );
        }
    }
}

fn user_named(subject: &str) -> Principal {
    Principal::User(UserPrincipal {
        pair: Pair::new("http://test-idp.com", subject),
        claims: Claims::from_json(
            r#"{"email":"secretmarker@mail.example","groups":["auditors"]}"#.to_string(),
        )
        .unwrap(),
        authenticated_at: Timestamp::from(1_000),
    })
}

/// An oplog search finds the records of a control by each role of their requester, never by the
/// other role and never by claims. `requester:/.+/` selects exactly the records of controls and
/// the update admissions, and no record of an internal effect.
#[test]
fn oplog_search_finds_control_records_by_each_role_of_their_requester() {
    let first = PublicCaller::new(
        &Caller {
            original: user_named("alpha"),
            immediate: user_named("bravo"),
            tokens: Vec::new(),
        },
        ClaimVisibility::Shown,
    );
    let second = PublicCaller::new(
        &Caller {
            original: user_named("charlie"),
            immediate: user_named("delta"),
            tokens: Vec::new(),
        },
        ClaimVisibility::Shown,
    );
    for (requester, original, immediate, other_original) in [
        (&first, "alpha", "bravo", "charlie"),
        (&second, "charlie", "delta", "alpha"),
    ] {
        for entry in public_control_records(requester) {
            for query in [
                format!("requester.original:{original}"),
                format!("requester.immediate:{immediate}"),
                format!("original:{original}"),
                format!("immediate:{immediate}"),
                format!("requester:{immediate}"),
                "requester:/.+/".to_string(),
            ] {
                assert!(
                    entry.matches(&CompiledQuery::parse(&query).unwrap()),
                    "{query} must match {entry:?}"
                );
            }
            for query in [
                format!("requester.original:{immediate}"),
                format!("requester.immediate:{original}"),
                format!("requester.original:{other_original}"),
                "secretmarker".to_string(),
                "requester:auditors".to_string(),
                "caller:alpha".to_string(),
            ] {
                assert!(
                    !entry.matches(&CompiledQuery::parse(&query).unwrap()),
                    "{query} must not match {entry:?}"
                );
            }
        }
    }

    let crash = CompiledQuery::parse("simulated-crash").unwrap();
    let resume_requested = CompiledQuery::parse("resume-requested").unwrap();
    for entry in public_control_records(&first)
        .into_iter()
        .chain(public_internal_records())
    {
        assert_eq!(
            entry.matches(&crash),
            matches!(entry, PublicOplogEntry::SimulatedCrash(_)),
            "{entry:?}"
        );
        assert_eq!(
            entry.matches(&resume_requested),
            matches!(entry, PublicOplogEntry::ResumeRequested(_)),
            "{entry:?}"
        );
    }

    let caller = PublicCaller::new(&Caller::entry(user_named("alpha")), ClaimVisibility::Shown);
    let mut oplog: Vec<PublicOplogEntry> = public_invocations_with_caller(caller.clone())
        .into_iter()
        .map(|invocation| {
            PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
                timestamp: Timestamp::from(2_000),
                not_before: None,
                invocation,
                ancestors: vec![],
            })
        })
        .collect();
    oplog.extend(public_internal_records());
    let admissions = vec![
        PublicOplogEntry::PendingUpdate(PendingUpdateParams {
            timestamp: Timestamp::from(2_000),
            target_revision: ComponentRevision::new(3).unwrap(),
            description: PublicUpdateDescription::Automatic(Empty {}),
            update_attempt_index: OplogIndex::from_u64(4),
            requester: caller.clone(),
        }),
        PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
            timestamp: Timestamp::from(2_000),
            not_before: None,
            invocation: PublicAgentInvocation::ManualUpdate(
                crate::model::oplog::ManualUpdateParameters {
                    target_revision: ComponentRevision::new(3).unwrap(),
                    requester: caller,
                },
            ),
            ancestors: vec![],
        }),
    ];
    let mut expected = public_control_records(&first);
    expected.extend(admissions);
    oplog.extend(expected.clone());
    let query = CompiledQuery::parse("requester:/.+/").unwrap();
    let selected: Vec<PublicOplogEntry> = oplog
        .into_iter()
        .filter(|entry| entry.matches(&query))
        .collect();
    assert_eq!(selected, expected);
}

/// Two agents, one with an invocation and agent work, so a decoder that drops an agent, an
/// invocation or the agent-work case fails the comparison.
fn sample_ancestors() -> crate::base_model::InvocationAncestors {
    use crate::base_model::{AgentId, AncestorInvocation, InvocationId};
    let a = AgentId(Uuid::from_u128(0xa));
    let b = AgentId(Uuid::from_u128(0xb));
    [
        (
            a,
            AncestorInvocation::Invocation(InvocationId(Uuid::from_u128(0x1))),
        ),
        (a, AncestorInvocation::AgentWork),
        (
            b,
            AncestorInvocation::Invocation(InvocationId(Uuid::from_u128(0x2))),
        ),
        (
            b,
            AncestorInvocation::Invocation(InvocationId(Uuid::from_u128(0x3))),
        ),
    ]
    .into_iter()
    .collect()
}

/// The parents that a request records: an agent invocation, a standalone tool invocation, agent
/// work, and none for a request from outside Golem.
fn sample_parent_invocations() -> Vec<Option<crate::base_model::ParentInvocation>> {
    use crate::base_model::{InvocationOwner, OwnedInvocationId, ParentInvocation};
    vec![
        Some(ParentInvocation::Invocation(OwnedInvocationId::new(
            AgentId::from_parts(7, 5),
            InvocationId(Uuid::from_u128(0x51)),
        ))),
        Some(ParentInvocation::Invocation(OwnedInvocationId::new(
            InvocationOwner::Tool(crate::model::tool::ToolName::try_from("report").unwrap()),
            InvocationId(Uuid::from_u128(0x52)),
        ))),
        Some(ParentInvocation::AgentWork(AgentId::from_parts(7, 6))),
        None,
    ]
}

#[test]
fn parent_invocation_roundtrips_through_request_payloads_and_public_invocations() {
    let caller = Caller::anonymous();
    let empty = || SchemaValue::Record { fields: vec![] };
    for parent in sample_parent_invocations() {
        // A request entry stores its payload without the operation.
        for payload in [
            AgentInvocationPayload::AgentInitialization {
                input: empty(),
                caller: caller.clone(),
                parent_invocation: parent.clone(),
            },
            AgentInvocationPayload::AgentMethod {
                method_name: "charge".to_string(),
                input: empty().try_into().unwrap(),
                allow_streams: false,
                caller: caller.clone(),
                parent_invocation: parent.clone(),
                scope_card: None,
            },
        ] {
            let invocation = crate::model::AgentInvocation::from_parts(
                InvocationId(Uuid::from_u128(0x60)),
                payload.clone(),
                crate::model::invocation_context::InvocationContextStack::fresh(),
                Default::default(),
            );
            let (_, from_invocation, _, _) = invocation.into_parts();
            assert_eq!(from_invocation, payload, "the invocation keeps its parent");
            let (operation, stored) = payload.clone().into_stored();
            let bytes = crate::serialization::serialize(&stored).unwrap();
            let decoded: StoredAgentInvocationPayload =
                crate::serialization::deserialize(&bytes).unwrap();
            assert_eq!(decoded.with_operation(operation).unwrap(), payload);
        }

        // The public form names the same parent, through protobuf and JSON.
        let public_parent = parent
            .as_ref()
            .map(crate::model::oplog::PublicParentInvocation::from);
        assert_eq!(
            public_parent
                .as_ref()
                .map(|public| crate::base_model::ParentInvocation::try_from(public).unwrap()),
            parent
        );
        let publics = [
            PublicAgentInvocation::AgentInitialization(AgentInitializationParameters {
                invocation_id: InvocationId(Uuid::from_u128(0x61)),
                constructor_parameters: typed(
                    SchemaType::tuple(Vec::new()),
                    SchemaValue::Tuple { elements: vec![] },
                ),
                trace_id: TraceId::generate(),
                trace_states: vec![],
                invocation_context: vec![vec![]],
                caller: public_sample_caller(),
                parent_invocation: public_parent.clone(),
            }),
            PublicAgentInvocation::AgentMethodInvocation(AgentMethodInvocationParameters {
                invocation_id: InvocationId(Uuid::from_u128(0x62)),
                method_name: "charge".to_string(),
                function_input: typed(
                    SchemaType::tuple(Vec::new()),
                    SchemaValue::Tuple { elements: vec![] },
                ),
                trace_id: TraceId::generate(),
                trace_states: vec![],
                invocation_context: vec![vec![]],
                caller: public_sample_caller(),
                parent_invocation: public_parent.clone(),
            }),
            PublicAgentInvocation::ExternalTool(
                crate::model::oplog::ExternalToolInvocationParameters {
                    invocation_id: InvocationId(Uuid::from_u128(0x63)),
                    tool_name: "report".to_string(),
                    command_path: vec!["run".to_string()],
                    input: typed(
                        SchemaType::tuple(Vec::new()),
                        SchemaValue::Tuple { elements: vec![] },
                    ),
                    trace_id: TraceId::generate(),
                    trace_states: vec![],
                    invocation_context: vec![vec![]],
                    caller: public_sample_caller(),
                    parent_invocation: public_parent.clone(),
                },
            ),
        ];
        for public in publics {
            let proto: golem_api_grpc::proto::golem::worker::PublicAgentInvocation =
                public.clone().try_into().unwrap();
            assert_eq!(PublicAgentInvocation::try_from(proto).unwrap(), public);
            let json = serde_json::to_string(&public).unwrap();
            assert_eq!(
                serde_json::from_str::<PublicAgentInvocation>(&json).unwrap(),
                public
            );
        }
    }
}
