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

use golem_api_grpc::proto::golem::worker::RawCardExpiredParameters;
use golem_api_grpc::proto::golem::worker::{
    RawApplicationSnapshot, RawRuntimeImage, raw_snapshot_parameters,
};

use super::cards::{
    card_holder_from_proto, card_holder_to_proto, deserialize_stored_card,
    invocation_wallet_pin_from_proto, invocation_wallet_pin_to_proto,
    raw_card_install_failure_from_proto, raw_card_install_failure_to_proto,
    raw_queued_card_event_from_proto, raw_queued_card_event_to_proto,
};
use super::spans::{
    raw_span_attributes_from_proto, raw_span_attributes_to_proto, raw_span_finished_from_proto,
    raw_span_finished_to_proto, raw_span_started_from_proto, raw_span_started_to_proto,
    span_data_from_proto, span_data_to_proto,
};
use super::{
    decode_attachment_control, decode_attachment_observation, host_stream_kind_from_proto,
    host_stream_kind_to_proto, oplog_error_kind_from_proto, oplog_error_kind_to_proto,
};
use crate::base_model::agent::AgentMode;
use crate::base_model::{InvocationCreationRecord, OplogIndex};
use crate::model::card::CardId;
use crate::model::invocation_context::TraceId;
use crate::model::oplog::payload::OplogPayload;
use crate::model::oplog::raw_types::{
    CreateParameters, CreateRequest, CreateRequestKind, DurableStreamEventSummary,
    DurableStreamOutcome, DurableStreamTerminalOutcome,
};
use crate::model::oplog::{
    AgentResourceId, DurableFunctionType, FailedSnapshotAssistedUpdateDetails, FinishedResult,
    LogLevel, OplogEntry, PublicOplogEntry, SnapshotAssistedUpdateDetails, SnapshotState,
    UpdateFailureClass,
};
use crate::resource_runtime::ResourceTypeId;

impl From<DurableStreamEventSummary>
    for golem_api_grpc::proto::golem::worker::RawDurableStreamEventSummary
{
    fn from(value: DurableStreamEventSummary) -> Self {
        use golem_api_grpc::proto::golem::worker::raw_durable_stream_event_summary::{
            Kind, Outcome, TerminalOrigin,
        };

        let terminal_origin = match &value {
            DurableStreamEventSummary::Terminal { origin, .. } => Some(match origin {
                crate::model::durable_stream::StreamTerminalOrigin::Source => {
                    TerminalOrigin::Source as i32
                }
                crate::model::durable_stream::StreamTerminalOrigin::Control => {
                    TerminalOrigin::Control as i32
                }
            }),
            _ => None,
        };
        let (kind, item_count, outcome) = match value {
            DurableStreamEventSummary::Registered => (Kind::Registered, None, None),
            DurableStreamEventSummary::Items { item_count } => {
                (Kind::Items, Some(item_count), None)
            }
            DurableStreamEventSummary::Terminal { outcome, .. } => (
                match outcome {
                    DurableStreamTerminalOutcome::Finished => Kind::TerminalFinished,
                    DurableStreamTerminalOutcome::Failed => Kind::TerminalFailed,
                    DurableStreamTerminalOutcome::ConsumerCancelled => {
                        Kind::TerminalConsumerCancelled
                    }
                },
                None,
                None,
            ),
            DurableStreamEventSummary::SessionResult => (Kind::SessionResult, None, None),
            DurableStreamEventSummary::SessionFinished { outcome } => {
                (Kind::SessionFinished, None, Some(outcome))
            }
            DurableStreamEventSummary::SessionCancellation => {
                (Kind::SessionCancellation, None, None)
            }
            DurableStreamEventSummary::SessionExpired => (Kind::SessionExpired, None, None),
        };
        Self {
            kind: kind as i32,
            item_count,
            terminal_origin,
            outcome: outcome.map(|outcome| match outcome {
                DurableStreamOutcome::Success => Outcome::Success as i32,
                DurableStreamOutcome::Error => Outcome::Error as i32,
            }),
        }
    }
}

impl TryFrom<golem_api_grpc::proto::golem::worker::RawDurableStreamEventSummary>
    for DurableStreamEventSummary
{
    type Error = String;

    fn try_from(
        value: golem_api_grpc::proto::golem::worker::RawDurableStreamEventSummary,
    ) -> Result<Self, Self::Error> {
        use golem_api_grpc::proto::golem::worker::raw_durable_stream_event_summary::{
            Kind, Outcome, TerminalOrigin,
        };

        let kind = Kind::try_from(value.kind).map_err(|error| error.to_string())?;
        let terminal_origin = value
            .terminal_origin
            .map(|origin| {
                Ok::<_, String>(
                    match TerminalOrigin::try_from(origin).map_err(|error| error.to_string())? {
                        TerminalOrigin::Source => {
                            crate::model::durable_stream::StreamTerminalOrigin::Source
                        }
                        TerminalOrigin::Control => {
                            crate::model::durable_stream::StreamTerminalOrigin::Control
                        }
                    },
                )
            })
            .transpose()?;
        let outcome = value
            .outcome
            .map(
                |outcome| match Outcome::try_from(outcome).map_err(|error| error.to_string())? {
                    Outcome::Success => Ok::<_, String>(DurableStreamOutcome::Success),
                    Outcome::Error => Ok(DurableStreamOutcome::Error),
                },
            )
            .transpose()?;
        match (kind, value.item_count, outcome, terminal_origin) {
            (Kind::Registered, None, None, None) => Ok(Self::Registered),
            (Kind::Items, Some(item_count), None, None) => Ok(Self::Items { item_count }),
            (Kind::TerminalFinished, None, None, Some(origin)) => Ok(Self::Terminal {
                outcome: DurableStreamTerminalOutcome::Finished,
                origin,
            }),
            (Kind::TerminalFailed, None, None, Some(origin)) => Ok(Self::Terminal {
                outcome: DurableStreamTerminalOutcome::Failed,
                origin,
            }),
            (Kind::TerminalConsumerCancelled, None, None, Some(origin)) => Ok(Self::Terminal {
                outcome: DurableStreamTerminalOutcome::ConsumerCancelled,
                origin,
            }),
            (Kind::SessionResult, None, None, None) => Ok(Self::SessionResult),
            (Kind::SessionFinished, None, Some(outcome), None) => {
                Ok(Self::SessionFinished { outcome })
            }
            (Kind::SessionCancellation, None, None, None) => Ok(Self::SessionCancellation),
            (Kind::SessionExpired, None, None, None) => Ok(Self::SessionExpired),
            _ => Err("Invalid durable stream event summary fields".to_string()),
        }
    }
}

/// Public protobuf entries supply observations, not authoritative Create metadata.
impl TryFrom<golem_api_grpc::proto::golem::worker::OplogEntry>
    for crate::model::oplog::OplogEnrichmentEntry
{
    type Error = String;

    fn try_from(value: golem_api_grpc::proto::golem::worker::OplogEntry) -> Result<Self, String> {
        let public: PublicOplogEntry = value.try_into()?;
        public.try_into()
    }
}

impl From<crate::model::InvocationRequestOperation>
    for golem_api_grpc::proto::golem::worker::RawInvocationRequestOperation
{
    fn from(value: crate::model::InvocationRequestOperation) -> Self {
        use crate::model::InvocationRequestOperation as Op;
        use golem_api_grpc::proto::golem::worker::RawExternalToolOperation;
        use golem_api_grpc::proto::golem::worker::raw_invocation_request_operation::Operation;
        let operation = match value {
            Op::ManualUpdate { target_revision } => {
                Operation::ManualUpdateTargetRevision(target_revision.get())
            }
            Op::AgentInitialization => Operation::AgentInitialization(()),
            Op::AgentMethod { method_name } => Operation::AgentMethod(method_name),
            Op::ExternalTool {
                tool_name,
                command_path,
            } => Operation::ExternalTool(RawExternalToolOperation {
                tool_name: tool_name.into_inner(),
                command_path,
            }),
            Op::LoadSnapshot => Operation::LoadSnapshot(()),
            Op::SaveSnapshot => Operation::SaveSnapshot(()),
            Op::ProcessOplogEntries => Operation::ProcessOplogEntries(()),
            Op::WebhookDelivery {
                webhook_number,
                request_bytes,
            } => Operation::WebhookDelivery(
                golem_api_grpc::proto::golem::worker::RawWebhookDeliveryOperation {
                    webhook_number,
                    request_bytes,
                },
            ),
        };
        Self {
            operation: Some(operation),
        }
    }
}

impl TryFrom<golem_api_grpc::proto::golem::worker::RawInvocationRequestOperation>
    for crate::model::InvocationRequestOperation
{
    type Error = String;

    fn try_from(
        value: golem_api_grpc::proto::golem::worker::RawInvocationRequestOperation,
    ) -> Result<Self, String> {
        use golem_api_grpc::proto::golem::worker::raw_invocation_request_operation::Operation;
        Ok(match value.operation.ok_or("Missing operation")? {
            Operation::ManualUpdateTargetRevision(target_revision) => Self::ManualUpdate {
                target_revision: target_revision.try_into()?,
            },
            Operation::AgentInitialization(()) => Self::AgentInitialization,
            Operation::AgentMethod(method_name) => Self::AgentMethod { method_name },
            Operation::ExternalTool(tool) => Self::ExternalTool {
                tool_name: tool.tool_name.try_into()?,
                command_path: tool.command_path,
            },
            Operation::LoadSnapshot(()) => Self::LoadSnapshot,
            Operation::SaveSnapshot(()) => Self::SaveSnapshot,
            Operation::ProcessOplogEntries(()) => Self::ProcessOplogEntries,
            Operation::WebhookDelivery(delivery) => Self::WebhookDelivery {
                webhook_number: delivery.webhook_number,
                request_bytes: delivery.request_bytes,
            },
        })
    }
}

fn oplog_payload_to_proto<T: desert_rust::BinaryCodec + std::fmt::Debug + Clone + PartialEq>(
    payload: OplogPayload<T>,
) -> Result<golem_api_grpc::proto::golem::worker::RawOplogPayload, String> {
    use golem_api_grpc::proto::golem::worker::raw_oplog_payload::Payload;
    use golem_api_grpc::proto::golem::worker::{RawExternalPayload, RawOplogPayload};
    match payload {
        OplogPayload::Inline(data) => {
            let bytes = crate::serialization::serialize(&data)?;
            Ok(RawOplogPayload {
                payload: Some(Payload::InlineData(bytes)),
            })
        }
        OplogPayload::SerializedInline { bytes, .. } => Ok(RawOplogPayload {
            payload: Some(Payload::InlineData(bytes)),
        }),
        OplogPayload::External {
            payload_id,
            md5_hash,
            ..
        } => Ok(RawOplogPayload {
            payload: Some(Payload::External(RawExternalPayload {
                payload_id: Some(payload_id.0.into()),
                md5_hash,
            })),
        }),
    }
}

pub(crate) fn removal_reason_to_proto(
    reason: crate::model::webhook::PendingInvocationRemovalReason,
) -> golem_api_grpc::proto::golem::worker::PendingInvocationRemovalReason {
    use crate::model::webhook::PendingInvocationRemovalReason as Reason;
    use golem_api_grpc::proto::golem::worker::PendingInvocationRemovalReason as Proto;
    match reason {
        Reason::Age => Proto::Age,
        Reason::Failed => Proto::Failed,
    }
}

pub(crate) fn removal_reason_from_proto(
    reason: i32,
) -> Result<crate::model::webhook::PendingInvocationRemovalReason, String> {
    use crate::model::webhook::PendingInvocationRemovalReason as Reason;
    use golem_api_grpc::proto::golem::worker::PendingInvocationRemovalReason as Proto;
    match Proto::try_from(reason)
        .map_err(|error| format!("Invalid pending invocation removal reason: {error}"))?
    {
        Proto::Age => Ok(Reason::Age),
        Proto::Failed => Ok(Reason::Failed),
    }
}

fn oplog_payload_from_proto<T: desert_rust::BinaryCodec + std::fmt::Debug + Clone + PartialEq>(
    proto: golem_api_grpc::proto::golem::worker::RawOplogPayload,
) -> Result<OplogPayload<T>, String> {
    use golem_api_grpc::proto::golem::worker::raw_oplog_payload::Payload;
    match proto.payload.ok_or("Missing payload in RawOplogPayload")? {
        Payload::InlineData(bytes) => Ok(OplogPayload::SerializedInline {
            bytes,
            cached: None,
        }),
        Payload::External(ext) => {
            let payload_id = crate::model::oplog::raw_types::PayloadId(uuid::Uuid::from(
                ext.payload_id.ok_or("Missing payload_id")?,
            ));
            Ok(OplogPayload::External {
                payload_id,
                md5_hash: ext.md5_hash,
                cached: None,
            })
        }
    }
}

fn durable_function_type_to_proto(
    dft: DurableFunctionType,
) -> golem_api_grpc::proto::golem::worker::WrappedFunctionType {
    use golem_api_grpc::proto::golem::worker::wrapped_function_type;
    match dft {
        DurableFunctionType::ReadLocal => {
            golem_api_grpc::proto::golem::worker::WrappedFunctionType {
                r#type: wrapped_function_type::Type::ReadLocal as i32,
            }
        }
        DurableFunctionType::WriteLocal => {
            golem_api_grpc::proto::golem::worker::WrappedFunctionType {
                r#type: wrapped_function_type::Type::WriteLocal as i32,
            }
        }
        DurableFunctionType::ReadRemote => {
            golem_api_grpc::proto::golem::worker::WrappedFunctionType {
                r#type: wrapped_function_type::Type::ReadRemote as i32,
            }
        }
        DurableFunctionType::WriteRemote => {
            golem_api_grpc::proto::golem::worker::WrappedFunctionType {
                r#type: wrapped_function_type::Type::WriteRemote as i32,
            }
        }
    }
}

fn durable_function_type_from_proto(
    wft: golem_api_grpc::proto::golem::worker::WrappedFunctionType,
) -> Result<DurableFunctionType, String> {
    use golem_api_grpc::proto::golem::worker::wrapped_function_type;
    match wrapped_function_type::Type::try_from(wft.r#type).map_err(|err| err.to_string())? {
        wrapped_function_type::Type::ReadLocal => Ok(DurableFunctionType::ReadLocal),
        wrapped_function_type::Type::WriteLocal => Ok(DurableFunctionType::WriteLocal),
        wrapped_function_type::Type::ReadRemote => Ok(DurableFunctionType::ReadRemote),
        wrapped_function_type::Type::WriteRemote => Ok(DurableFunctionType::WriteRemote),
    }
}

fn update_description_to_proto(
    desc: crate::model::oplog::raw_types::UpdateDescription,
) -> Result<golem_api_grpc::proto::golem::worker::RawUpdateDescription, String> {
    use golem_api_grpc::proto::golem::worker::raw_update_description::Description;
    use golem_api_grpc::proto::golem::worker::{
        RawSnapshotAssistedAutomaticUpdate, RawSnapshotBasedUpdate, RawUpdateDescription,
    };

    use crate::model::oplog::raw_types::UpdateDescription;
    match desc {
        UpdateDescription::Automatic { target_revision } => Ok(RawUpdateDescription {
            description: Some(Description::AutomaticTargetRevision(target_revision.into())),
        }),
        UpdateDescription::SnapshotAssistedAutomatic {
            target_revision,
            source_component_revision,
            source_revision_start_index,
            snapshot_index,
            snapshot_revision,
            filesystem_snapshot,
            snapshot_bootstrap,
        } => Ok(RawUpdateDescription {
            description: Some(Description::SnapshotAssistedAutomatic(
                RawSnapshotAssistedAutomaticUpdate {
                    target_revision: target_revision.into(),
                    source_component_revision: source_component_revision.into(),
                    source_revision_start_index: source_revision_start_index.into(),
                    snapshot_index: snapshot_index.into(),
                    snapshot_revision: snapshot_revision.into(),
                    filesystem_snapshot: filesystem_snapshot.map(String::from),
                    snapshot_bootstrap: snapshot_bootstrap.map(oplog_region_to_proto),
                },
            )),
        }),
        UpdateDescription::SnapshotBased {
            target_revision,
            payload,
            mime_type,
            filesystem_snapshot,
        } => Ok(RawUpdateDescription {
            description: Some(Description::SnapshotBased(RawSnapshotBasedUpdate {
                target_revision: target_revision.into(),
                payload: Some(oplog_payload_to_proto(payload)?),
                mime_type,
                filesystem_snapshot: filesystem_snapshot.map(String::from),
            })),
        }),
    }
}

fn oplog_region_to_proto(
    region: crate::model::regions::OplogRegion,
) -> golem_api_grpc::proto::golem::worker::RawOplogRegion {
    golem_api_grpc::proto::golem::worker::RawOplogRegion {
        start: region.start.into(),
        end: region.end.into(),
    }
}

fn oplog_region_from_proto(
    region: golem_api_grpc::proto::golem::worker::RawOplogRegion,
) -> crate::model::regions::OplogRegion {
    crate::model::regions::OplogRegion {
        start: OplogIndex::from_u64(region.start),
        end: OplogIndex::from_u64(region.end),
    }
}

fn raw_snapshot_fault_to_proto(
    fault: crate::model::oplog::raw_types::SnapshotFault,
) -> golem_api_grpc::proto::golem::worker::RawSnapshotFault {
    use golem_api_grpc::proto::golem::worker::RawSnapshotFault;

    use crate::model::oplog::raw_types::SnapshotFault;
    match fault {
        SnapshotFault::Unavailable => RawSnapshotFault::Unavailable,
        SnapshotFault::Incompatible => RawSnapshotFault::Incompatible,
    }
}

fn raw_snapshot_fault_from_proto(
    value: i32,
) -> Result<crate::model::oplog::raw_types::SnapshotFault, String> {
    use golem_api_grpc::proto::golem::worker::RawSnapshotFault;

    use crate::model::oplog::raw_types::SnapshotFault;
    match RawSnapshotFault::try_from(value)
        .map_err(|_| format!("Invalid snapshot fault: {value}"))?
    {
        RawSnapshotFault::Unavailable => Ok(SnapshotFault::Unavailable),
        RawSnapshotFault::Incompatible => Ok(SnapshotFault::Incompatible),
    }
}

fn update_description_from_proto(
    proto: golem_api_grpc::proto::golem::worker::RawUpdateDescription,
) -> Result<crate::model::oplog::raw_types::UpdateDescription, String> {
    use golem_api_grpc::proto::golem::worker::raw_update_description::Description;

    use crate::model::oplog::raw_types::UpdateDescription;
    match proto
        .description
        .ok_or("Missing description in RawUpdateDescription")?
    {
        Description::AutomaticTargetRevision(rev) => Ok(UpdateDescription::Automatic {
            target_revision: rev.try_into().map_err(|e: String| e)?,
        }),
        Description::SnapshotAssistedAutomatic(update) => {
            Ok(UpdateDescription::SnapshotAssistedAutomatic {
                target_revision: update.target_revision.try_into().map_err(|e: String| e)?,
                source_component_revision: update
                    .source_component_revision
                    .try_into()
                    .map_err(|e: String| e)?,
                source_revision_start_index: OplogIndex::from_u64(
                    update.source_revision_start_index,
                ),
                snapshot_index: OplogIndex::from_u64(update.snapshot_index),
                snapshot_revision: update.snapshot_revision.try_into().map_err(|e: String| e)?,
                filesystem_snapshot: update
                    .filesystem_snapshot
                    .map(|name| name.parse())
                    .transpose()?,
                snapshot_bootstrap: update.snapshot_bootstrap.map(oplog_region_from_proto),
            })
        }
        Description::SnapshotBased(snap) => Ok(UpdateDescription::SnapshotBased {
            target_revision: snap.target_revision.try_into().map_err(|e: String| e)?,
            payload: oplog_payload_from_proto(
                snap.payload
                    .ok_or("Missing payload in SnapshotBasedUpdate")?,
            )?,
            mime_type: snap.mime_type,
            filesystem_snapshot: snap
                .filesystem_snapshot
                .map(|name| name.parse())
                .transpose()?,
        }),
    }
}

#[allow(deprecated)]
impl TryFrom<OplogEntry> for golem_api_grpc::proto::golem::worker::RawOplogEntry {
    type Error = String;

    fn try_from(
        value: OplogEntry,
    ) -> Result<golem_api_grpc::proto::golem::worker::RawOplogEntry, String> {
        use golem_api_grpc::proto::golem::worker::raw_oplog_entry::Entry;
        use golem_api_grpc::proto::golem::worker::{
            RawActivatePluginParameters, RawAgentInvocationFailedParameters,
            RawAgentInvocationFinishedParameters, RawAgentInvocationSettledParameters,
            RawAgentInvocationStartedParameters, RawBeginRemoteTransactionParameters,
            RawCancelPendingInvocationParameters, RawCancelledParameters, RawCardDerivedParameters,
            RawCardEventQueuedParameters, RawCardInstallFailedParameters,
            RawCardInstalledParameters, RawCardRevokedCascadeParameters, RawCardRevokedParameters,
            RawCardTransferConfirmedParameters, RawCardTransferStartedParameters,
            RawCardTransferredParameters, RawCompletionDeliveredParameters,
            RawCompletionDiscardedParameters, RawCreateParameters, RawCreateResourceParameters,
            RawDeactivatePluginParameters, RawDropResourceParameters,
            RawDurableStreamRecordParameters, RawEndParameters, RawEnvVar, RawErrorParameters,
            RawFailedSnapshotAssistedUpdateDetails, RawFailedUpdateParameters,
            RawFilesystemOrderingPointParameters, RawGrowMemoryParameters,
            RawHostStreamFrameParameters, RawLogParameters, RawOplogProcessorCheckpointParameters,
            RawOplogRegion, RawPendingAgentInvocationParameters, RawPendingUpdateParameters,
            RawRemoteTransactionParameters, RawRemoveRetryPolicyParameters, RawResourceTypeId,
            RawRevertParameters, RawSetRetryPolicyParameters, RawSnapshotAssistedUpdateDetails,
            RawSnapshotConfirmedParameters, RawSnapshotParameters, RawStartParameters,
            RawSuccessfulUpdateParameters, RawTimestampOnly,
        };

        let timestamp = value.timestamp();
        let entity_parent_start_index = value
            .entity_parent_start_index()
            .map(|index| index.as_u64());
        let proto_ts: prost_types::Timestamp = timestamp.into();

        let entry = match value {
            OplogEntry::Create { parameters, .. } => {
                let CreateParameters {
                    component_id,
                    agent_type_name,
                    canonical_key,
                    constructor_parameters,
                    agent_id,
                    owner_kind,
                    agent_mode,
                    component_revision,
                    env,
                    environment_id,
                    created_by,
                    parent,
                    component_size,
                    initial_total_linear_memory_size,
                    initial_active_plugins,
                    local_agent_config,
                    instance_id,
                    create_request,
                    standalone_tool,
                    never_live,
                } = *parameters;
                Entry::Create(RawCreateParameters {
                    component_id: component_id.map(Into::into),
                    agent_type_name: agent_type_name.map(|name| name.0),
                    canonical_key,
                    constructor_parameters,
                    agent_id: Some(agent_id.into()),
                    owner_kind: owner_kind.into(),
                    agent_mode: golem_api_grpc::proto::golem::component::AgentMode::from(agent_mode)
                        as i32,
                    component_revision: component_revision.into(),
                    env: env
                        .into_iter()
                        .map(|(k, v)| RawEnvVar { key: k, value: v })
                        .collect(),
                    environment_id: Some(environment_id.into()),
                    created_by: Some(created_by.into()),
                    parent: parent.map(Into::into),
                    component_size,
                    initial_total_linear_memory_size,
                    initial_active_plugins: initial_active_plugins
                        .into_iter()
                        .map(Into::into)
                        .collect(),
                    local_agent_config: local_agent_config
                        .into_iter()
                        .map(|e| crate::serialization::serialize(&e))
                        .collect::<Result<Vec<_>, _>>()?,
                    instance_id: Some(instance_id.into()),
                    create_request: Some(create_request_to_proto(create_request)),
                    standalone_tool: standalone_tool
                        .map(|tool| crate::serialization::serialize(&tool))
                        .transpose()?,
                    never_live,
                })
            }
            OplogEntry::Start {
                parent_start_index,
                function_name,
                invocation_id,
                observational_owner,
                request,
                durable_function_type,
                span_started,
                denial,
                creation_record,
                ..
            } => Entry::Start(RawStartParameters {
                parent_start_index: parent_start_index.map(|id| id.as_u64()),
                function_name: function_name.to_string(),
                invocation_id: invocation_id.map(Into::into),
                observational_owner: observational_owner.map(|id| id.as_u64()),
                request: request.map(oplog_payload_to_proto).transpose()?,
                durable_function_type: Some(durable_function_type_to_proto(durable_function_type)),
                span_started: span_started.map(|span| raw_span_started_to_proto(*span)),
                denial,
                creation_record: creation_record
                    .map(|record| crate::serialization::serialize(&*record))
                    .transpose()?,
            }),
            OplogEntry::End {
                start_index,
                response,
                forced_commit,
                span_finished,
                span_attributes,
                ..
            } => Entry::End(RawEndParameters {
                start_index: start_index.as_u64(),
                response: response.map(oplog_payload_to_proto).transpose()?,
                forced_commit,
                span_finished: span_finished.map(raw_span_finished_to_proto),
                span_attributes: span_attributes.map(raw_span_attributes_to_proto),
            }),
            OplogEntry::Cancelled {
                start_index,
                partial,
                span_finished,
                awaited_rpc_binding,
                ..
            } => Entry::Cancelled(RawCancelledParameters {
                start_index: start_index.as_u64(),
                partial: partial.map(oplog_payload_to_proto).transpose()?,
                span_finished: span_finished.map(raw_span_finished_to_proto),
                awaited_rpc_binding: awaited_rpc_binding.map(|index| index.as_u64()),
            }),
            OplogEntry::CompletionDiscarded { start_index, .. } => {
                Entry::CompletionDiscarded(RawCompletionDiscardedParameters {
                    start_index: start_index.as_u64(),
                })
            }
            OplogEntry::CompletionDelivered { start_index, .. } => {
                Entry::CompletionDelivered(RawCompletionDeliveredParameters {
                    start_index: start_index.as_u64(),
                })
            }
            OplogEntry::FilesystemOrderingPoint { anchor, point, .. } => {
                Entry::FilesystemOrderingPoint(RawFilesystemOrderingPointParameters {
                    anchor: anchor.as_u64(),
                    point,
                })
            }
            OplogEntry::AgentInvocationStarted {
                invocation_id,
                operation,
                payload,
                trace_id,
                trace_states,
                invocation_context,
                wallet_pin,
                ancestors,
                ..
            } => Entry::AgentInvocationStarted(RawAgentInvocationStartedParameters {
                invocation_id: Some(invocation_id.into()),
                operation: Some((*operation).into()),
                payload: Some(oplog_payload_to_proto(payload)?),
                trace_id: trace_id.to_string(),
                trace_states,
                invocation_context: invocation_context
                    .into_iter()
                    .map(span_data_to_proto)
                    .collect(),
                wallet_pin: Some(invocation_wallet_pin_to_proto(*wallet_pin)),
                ancestors: Some(ancestors.as_ref().into()),
            }),
            OplogEntry::AgentInvocationReturned {
                invocation_id, result, method_name, component_revision, ..
            } => Entry::AgentInvocationReturned(
                golem_api_grpc::proto::golem::worker::RawAgentInvocationReturnedParameters {
                    invocation_id: Some(invocation_id.into()),
                    result: Some(oplog_payload_to_proto(result)?),
                    method_name,
                    component_revision: component_revision.into(),
                }
            ),
            OplogEntry::AgentInvocationFinished {
                invocation_id,
                result,
                method_name,
                consumed_fuel,
                component_revision,
                awaits_settlement,
                ..
            } => Entry::AgentInvocationFinished(RawAgentInvocationFinishedParameters {
                invocation_id: Some(invocation_id.into()),
                result: Some(golem_api_grpc::proto::golem::worker::RawFinishedResult {
                    result: Some(match result {
                        FinishedResult::Payload(payload) => golem_api_grpc::proto::golem::worker::raw_finished_result::Result::Payload(oplog_payload_to_proto(payload)?),
                        FinishedResult::Returned(index) => golem_api_grpc::proto::golem::worker::raw_finished_result::Result::Returned(index.into()),
                    }),
                }),
                method_name,
                consumed_fuel,
                component_revision: component_revision.into(),
                awaits_settlement,
            }),
            OplogEntry::AgentInvocationFailed {
                invocation_id,
                error,
                start_index,
                awaits_settlement,
                ..
            } => Entry::AgentInvocationFailed(RawAgentInvocationFailedParameters {
                invocation_id: Some(invocation_id.into()),
                error: Some(error.into()),
                start_index: start_index.into(),
                awaits_settlement,
            }),
            OplogEntry::AgentInvocationSettled {
                invocation_id,
                consumed_fuel,
                ..
            } => Entry::AgentInvocationSettled(RawAgentInvocationSettledParameters {
                invocation_id: Some(invocation_id.into()),
                consumed_fuel,
            }),
            OplogEntry::RpcWaiterRegistered {
                invocation_id,
                waiter_agent_id,
                waiter_environment_id,
                waiter_fingerprint,
                ..
            } => Entry::RpcWaiterRegistered(
                golem_api_grpc::proto::golem::worker::RawRpcWaiterRegisteredParameters {
                    invocation_id: Some(invocation_id.into()),
                    waiter_agent_id: Some(waiter_agent_id.into()),
                    waiter_environment_id: Some(waiter_environment_id.into()),
                    waiter_fingerprint: Some(waiter_fingerprint.0.into()),
                },
            ),
            OplogEntry::RpcWaitersWoken { invocation_id, .. } => Entry::RpcWaitersWoken(
                golem_api_grpc::proto::golem::worker::RawRpcWaitersWokenParameters {
                    invocation_id: Some(invocation_id.into()),
                },
            ),
            OplogEntry::Suspend { .. } => Entry::Suspend(RawTimestampOnly {}),
            OplogEntry::Error {
                kind,
                invocation_id,
                error,
                retry_from,
                retry_policy_state,
                retry_at,
                retrying_start_index,
                ..
            } => Entry::Error(RawErrorParameters {
                error: Some(error.into()),
                kind: oplog_error_kind_to_proto(kind) as i32,
                invocation_id: invocation_id.map(Into::into),
                retry_from: retry_from.into(),
                retry_policy_state: retry_policy_state
                    .map(|s| crate::serialization::serialize(&s))
                    .transpose()?,
                retry_at: retry_at.map(Into::into),
                retrying_start_index: retrying_start_index.map(Into::into),
            }),
            OplogEntry::RecoverySucceeded { .. } => Entry::RecoverySucceeded(RawTimestampOnly {}),
            OplogEntry::Interrupted { .. } => Entry::Interrupted(RawTimestampOnly {}),
            OplogEntry::Exited { .. } => Entry::Exited(RawTimestampOnly {}),
            OplogEntry::PendingAgentInvocation {
                not_before,
                invocation_id,
                operation,
                payload,
                trace_id,
                trace_states,
                invocation_context,
                ancestors,
                caller_waits,
                creation_record,
                ..
            } => Entry::PendingAgentInvocation(RawPendingAgentInvocationParameters {
                not_before: not_before.map(Into::into),
                invocation_id: Some(invocation_id.into()),
                operation: Some((*operation).into()),
                payload: Some(oplog_payload_to_proto(payload)?),
                trace_id: trace_id.to_string(),
                trace_states,
                invocation_context: invocation_context
                    .into_iter()
                    .map(span_data_to_proto)
                    .collect(),
                ancestors: Some(ancestors.as_ref().into()),
                caller_waits,
                creation_record: creation_record.map(|record| record.0),
            }),
            OplogEntry::PendingUpdate {
                timestamp: _,
                description,
                update_attempt_index,
                requester,
            } => Entry::PendingUpdate(RawPendingUpdateParameters {
                description: Some(update_description_to_proto(description)?),
                update_attempt_index: update_attempt_index.map(Into::into),
                requester: Some((*requester).into()),
            }),
            OplogEntry::SuccessfulUpdate {
                target_revision,
                new_component_size,
                new_total_linear_memory_size,
                new_active_plugins,
                snapshot_assisted_details,
                bootstrap,
                ..
            } => Entry::SuccessfulUpdate(RawSuccessfulUpdateParameters {
                target_revision: target_revision.into(),
                new_component_size,
                new_total_linear_memory_size,
                new_active_plugins: new_active_plugins.into_iter().map(Into::into).collect(),
                snapshot_assisted_details: snapshot_assisted_details.map(|details| {
                    RawSnapshotAssistedUpdateDetails {
                        pending_update_index: details.pending_update_index.into(),
                        source_component_revision: details.source_component_revision.into(),
                        source_revision_start_index: details.source_revision_start_index.into(),
                        snapshot_index: details.snapshot_index.into(),
                    }
                }),
                bootstrap: bootstrap.map(oplog_region_to_proto),
            }),
            OplogEntry::FailedUpdate {
                target_revision,
                details,
                snapshot_assisted_details,
                update_attempt_index,
                snapshot_fault,
                failure_class,
                divergence,
                ..
            } => Entry::FailedUpdate(RawFailedUpdateParameters {
                target_revision: target_revision.into(),
                details,
                snapshot_assisted_details: snapshot_assisted_details.map(|details| {
                    RawFailedSnapshotAssistedUpdateDetails {
                        pending_update_index: details.pending_update_index.into(),
                        source_component_revision: details.source_component_revision.into(),
                        source_revision_start_index: details.source_revision_start_index.into(),
                        snapshot_index: details.snapshot_index.into(),
                    }
                }),
                update_attempt_index: update_attempt_index.map(Into::into),
                snapshot_fault: snapshot_fault
                    .map(|fault| raw_snapshot_fault_to_proto(fault) as i32),
                failure_class: failure_class.proto_number(),
                divergence: divergence
                    .map(|divergence| (*divergence).try_into())
                    .transpose()?,
            }),
            OplogEntry::GrowMemory { delta, .. } => {
                Entry::GrowMemory(RawGrowMemoryParameters { delta })
            }
            OplogEntry::MemorySizeReconciled { bytes, .. } => Entry::MemorySizeReconciled(
                golem_api_grpc::proto::golem::worker::RawMemorySizeReconciledParameters { bytes },
            ),
            OplogEntry::CreateResource {
                id,
                resource_type_id,
                ..
            } => Entry::CreateResource(RawCreateResourceParameters {
                id: id.0,
                resource_type_id: Some(RawResourceTypeId {
                    name: resource_type_id.name,
                    owner: resource_type_id.owner,
                }),
            }),
            OplogEntry::DropResource {
                id,
                resource_type_id,
                ..
            } => Entry::DropResource(RawDropResourceParameters {
                id: id.0,
                resource_type_id: Some(RawResourceTypeId {
                    name: resource_type_id.name,
                    owner: resource_type_id.owner,
                }),
            }),
            OplogEntry::Log {
                parent_start_index,
                invocation,
                level,
                context,
                message,
                trace_context,
                ..
            } => Entry::Log(RawLogParameters {
                level: Into::<golem_api_grpc::proto::golem::worker::OplogLogLevel>::into(level)
                    as i32,
                context,
                message,
                parent_start_index: parent_start_index.map(|index| index.as_u64()),
                trace_context: trace_context.map(Into::into),
                invocation: invocation.map(|index| index.as_u64()),
            }),
            OplogEntry::Restart { .. } => Entry::Restart(RawTimestampOnly {}),
            OplogEntry::Resumed { requester, .. } => {
                Entry::Resumed(golem_api_grpc::proto::golem::worker::RawResumedParameters {
                    requester: requester.map(|requester| (*requester).into()),
                })
            }
            OplogEntry::ActivatePlugin {
                installation_id,
                requester,
                ..
            } => Entry::ActivatePlugin(RawActivatePluginParameters {
                installation_id: Some(installation_id.into()),
                requester: Some((*requester).into()),
            }),
            OplogEntry::DeactivatePlugin {
                installation_id,
                requester,
                ..
            } => Entry::DeactivatePlugin(RawDeactivatePluginParameters {
                installation_id: Some(installation_id.into()),
                requester: Some((*requester).into()),
            }),
            OplogEntry::Revert {
                dropped_region,
                restored_revision,
                requester,
                ..
            } => Entry::Revert(RawRevertParameters {
                dropped_region: Some(RawOplogRegion {
                    start: dropped_region.start.into(),
                    end: dropped_region.end.into(),
                }),
                restored_revision: restored_revision.into(),
                requester: Some((*requester).into()),
            }),
            OplogEntry::SimulatedCrash { requester, .. } => Entry::SimulatedCrash(
                golem_api_grpc::proto::golem::worker::RawSimulatedCrashParameters {
                    requester: Some((*requester).into()),
                },
            ),
            OplogEntry::ResumeRequested { requester, .. } => Entry::ResumeRequested(
                golem_api_grpc::proto::golem::worker::RawResumeRequestedParameters {
                    requester: Some((*requester).into()),
                },
            ),
            OplogEntry::CancelPendingInvocation {
                invocation_id,
                requester,
                removal_reason,
                ..
            } => Entry::CancelPendingInvocation(RawCancelPendingInvocationParameters {
                invocation_id: Some(invocation_id.into()),
                requester: requester.map(|requester| (*requester).into()),
                removal_reason: removal_reason.map(|reason| removal_reason_to_proto(reason) as i32),
            }),
            OplogEntry::InvocationCancelRequested { invocation_id, .. } => {
                Entry::InvocationCancelRequested(
                    golem_api_grpc::proto::golem::worker::RawInvocationCancelRequestedParameters {
                        invocation_id: Some(invocation_id.into()),
                    },
                )
            }
            OplogEntry::InvocationCancelDelivered { invocation_id, .. } => {
                Entry::InvocationCancelDelivered(
                    golem_api_grpc::proto::golem::worker::RawInvocationCancelDeliveredParameters {
                        invocation_id: Some(invocation_id.into()),
                    },
                )
            }
            OplogEntry::BeginRemoteTransaction {
                transaction_id,
                original_begin_index,
                ..
            } => Entry::BeginRemoteTransaction(RawBeginRemoteTransactionParameters {
                transaction_id: String::from(transaction_id),
                original_begin_index: original_begin_index.into(),
            }),
            OplogEntry::PreCommitRemoteTransaction { begin_index, .. } => {
                Entry::PreCommitRemoteTransaction(RawRemoteTransactionParameters {
                    begin_index: begin_index.into(),
                })
            }
            OplogEntry::PreRollbackRemoteTransaction { begin_index, .. } => {
                Entry::PreRollbackRemoteTransaction(RawRemoteTransactionParameters {
                    begin_index: begin_index.into(),
                })
            }
            OplogEntry::CommittedRemoteTransaction { begin_index, .. } => {
                Entry::CommittedRemoteTransaction(RawRemoteTransactionParameters {
                    begin_index: begin_index.into(),
                })
            }
            OplogEntry::RolledBackRemoteTransaction { begin_index, .. } => {
                Entry::RolledBackRemoteTransaction(RawRemoteTransactionParameters {
                    begin_index: begin_index.into(),
                })
            }
            OplogEntry::Snapshot {
                state,
                active_cards,
                wallet_generation,
                filesystem_snapshot,
                bootstrap,
                ..
            } => Entry::Snapshot(RawSnapshotParameters {
                state: Some(match state {
                    SnapshotState::Application { data, mime_type } => {
                        raw_snapshot_parameters::State::Application(RawApplicationSnapshot {
                            data: Some(oplog_payload_to_proto(data)?),
                            mime_type,
                        })
                    }
                    SnapshotState::RuntimeImage {
                        payload,
                        size,
                        base,
                        binding,
                        digest,
                    } => raw_snapshot_parameters::State::RuntimeImage(RawRuntimeImage {
                        payload: Some(oplog_payload_to_proto(payload)?),
                        size,
                        base: Some(base.into()),
                        binding: Some((*binding).into()),
                        digest: Some((*digest).into()),
                    }),
                }),
                active_cards: active_cards
                    .into_iter()
                    .map(|card| crate::serialization::serialize(&card))
                    .collect::<Result<Vec<_>, _>>()?,
                wallet_generation,
                filesystem_snapshot: filesystem_snapshot.map(String::from),
                bootstrap: bootstrap.map(oplog_region_to_proto),
            }),
            OplogEntry::SnapshotConfirmed {
                filesystem_snapshot,
                ..
            } => Entry::SnapshotConfirmed(RawSnapshotConfirmedParameters {
                filesystem_snapshot: filesystem_snapshot.into(),
            }),
            OplogEntry::PeriodicSnapshotRejections {
                fingerprint, indexes, ..
            } => Entry::PeriodicSnapshotRejections(
                golem_api_grpc::proto::golem::worker::RawPeriodicSnapshotRejectionsParameters {
                    fingerprint: Some(fingerprint.0.into()),
                    indexes: indexes.into_iter().map(Into::into).collect(),
                },
            ),
            OplogEntry::SpanClosed {
                resource_start_index,
                span_finished,
                ..
            } => Entry::SpanClosed(
                golem_api_grpc::proto::golem::worker::RawSpanClosedParameters {
                    resource_start_index: resource_start_index.map(|index| index.as_u64()),
                    span_finished: Some(raw_span_finished_to_proto(span_finished)),
                },
            ),
            OplogEntry::OplogProcessorCheckpoint {
                installation_id,
                source_component_revision,
                target_agent_id,
                confirmed_up_to,
                sending_up_to,
                last_batch_start,
                delivery,
                ..
            } => Entry::OplogProcessorCheckpoint(RawOplogProcessorCheckpointParameters {
                installation_id: Some(installation_id.into()),
                source_component_revision: source_component_revision.into(),
                target_agent_id: Some(target_agent_id.into()),
                confirmed_up_to: confirmed_up_to.into(),
                sending_up_to: sending_up_to.into(),
                last_batch_start: last_batch_start.into(),
                delivery,
            }),
            OplogEntry::SetRetryPolicy {
                policy,
                invocation_id,
                ..
            } => Entry::SetRetryPolicy(RawSetRetryPolicyParameters {
                policy: Some((*policy).into()),
                invocation_id: invocation_id.map(Into::into),
            }),
            OplogEntry::RemoveRetryPolicy {
                name,
                invocation_id,
                ..
            } => Entry::RemoveRetryPolicy(RawRemoveRetryPolicyParameters {
                name,
                invocation_id: invocation_id.map(Into::into),
            }),
            OplogEntry::CardRevoked {
                timestamp,
                queued_event_index,
                card_id,
                wallet_generation,
                ..
            } => Entry::CardRevoked(RawCardRevokedParameters {
                timestamp: Some(timestamp.into()),
                queued_event_index: queued_event_index.into(),
                card_id: Some(card_id.0.into()),
                wallet_generation,
            }),
            OplogEntry::CardEventQueued {
                timestamp, event, ..
            } => Entry::CardEventQueued(RawCardEventQueuedParameters {
                timestamp: Some(timestamp.into()),
                event: Some(raw_queued_card_event_to_proto(*event)?),
            }),
            OplogEntry::CardInstalled {
                timestamp,
                queued_event_index,
                card,
                wallet_generation,
                ..
            } => Entry::CardInstalled(RawCardInstalledParameters {
                timestamp: Some(timestamp.into()),
                queued_event_index: queued_event_index.map(Into::into),
                card: crate::serialization::serialize(&card)?,
                wallet_generation,
            }),
            OplogEntry::CardInstallFailed {
                timestamp,
                queued_event_index,
                card_id,
                reason,
                ..
            } => Entry::CardInstallFailed(RawCardInstallFailedParameters {
                timestamp: Some(timestamp.into()),
                queued_event_index: queued_event_index.into(),
                card_id: Some(card_id.0.into()),
                reason: raw_card_install_failure_to_proto(reason) as i32,
            }),
            OplogEntry::SecretStandInCreated { timestamp, mapping } => Entry::SecretStandInCreated(
                golem_api_grpc::proto::golem::worker::RawSecretStandInCreatedParameters {
                    timestamp: Some(timestamp.into()),
                    mapping: crate::serialization::serialize(&mapping)?,
                },
            ),
            OplogEntry::WebhookCreated {
                number,
                kind,
                options,
                creation_card,
                ..
            } => Entry::WebhookCreated(
                golem_api_grpc::proto::golem::worker::RawWebhookCreatedParameters {
                    number,
                    kind: crate::serialization::serialize(&kind)?,
                    options: crate::serialization::serialize(&options)?,
                    creation_card: creation_card
                        .map(|card| crate::serialization::serialize(&card))
                        .transpose()?,
                },
            ),
            OplogEntry::PromiseCreated {
                number,
                schema,
                creating_invocation_id,
                creation_card,
                ..
            } => Entry::PromiseCreated(
                golem_api_grpc::proto::golem::worker::RawPromiseCreatedParameters {
                    number,
                    schema: Some(oplog_payload_to_proto(schema)?),
                    creating_invocation_id: Some(creating_invocation_id.into()),
                    creation_card: creation_card
                        .map(|card| crate::serialization::serialize(&card))
                        .transpose()?,
                },
            ),
            OplogEntry::WebhookClosed { number, .. } => Entry::WebhookClosed(
                golem_api_grpc::proto::golem::worker::RawWebhookNumberParameters { number },
            ),
            OplogEntry::PromiseCompleted { number, value, .. } => Entry::PromiseCompleted(
                golem_api_grpc::proto::golem::worker::RawPromiseCompletedParameters {
                    number,
                    value: Some(oplog_payload_to_proto(value)?),
                },
            ),
            OplogEntry::WebhookGate { number, open, .. } => Entry::WebhookGate(
                golem_api_grpc::proto::golem::worker::RawWebhookGateParameters { number, open },
            ),
            OplogEntry::CardDerived {
                timestamp,
                card,
                wallet_generation,
                transfer_id,
                ..
            } => Entry::CardDerived(RawCardDerivedParameters {
                timestamp: Some(timestamp.into()),
                card: crate::serialization::serialize(&card)?,
                wallet_generation,
                transfer_id: transfer_id.map(Into::into),
            }),
            OplogEntry::CardTransferStarted {
                timestamp,
                transfer_id,
                card_id,
                source_holder,
                target_holder,
                source_wallet_generation,
                ..
            } => Entry::CardTransferStarted(RawCardTransferStartedParameters {
                timestamp: Some(timestamp.into()),
                transfer_id: Some(transfer_id.into()),
                card_id: Some(card_id.0.into()),
                source_holder: Some(card_holder_to_proto(source_holder)),
                target_holder: Some(card_holder_to_proto(target_holder)),
                source_wallet_generation,
            }),
            OplogEntry::CardTransferred {
                timestamp,
                transfer_id,
                source_card_id,
                installed_card_id,
                target_holder,
                card,
                target_wallet_generation,
                ..
            } => {
                if card.card_id() != installed_card_id {
                    return Err(
                        "Transferred card payload does not match installed_card_id".to_string()
                    );
                }
                Entry::CardTransferred(RawCardTransferredParameters {
                    timestamp: Some(timestamp.into()),
                    transfer_id: Some(transfer_id.into()),
                    source_card_id: Some(source_card_id.0.into()),
                    installed_card_id: Some(installed_card_id.0.into()),
                    target_holder: Some(card_holder_to_proto(target_holder)),
                    card: crate::serialization::serialize(&card)?,
                    target_wallet_generation,
                })
            }
            OplogEntry::CardRevokedCascade {
                timestamp,
                revoked_card_ids,
                affected_wallets,
                local_wallet_generation,
                ..
            } => Entry::CardRevokedCascade(RawCardRevokedCascadeParameters {
                timestamp: Some(timestamp.into()),
                revoked_card_ids: revoked_card_ids.into_iter().map(|id| id.0.into()).collect(),
                affected_wallets: affected_wallets
                    .into_iter()
                    .map(card_holder_to_proto)
                    .collect(),
                local_wallet_generation,
            }),
            OplogEntry::CardTransferConfirmed {
                timestamp,
                transfer_id,
                source_card_id,
                installed_card_id,
                target_holder,
                ..
            } => Entry::CardTransferConfirmed(RawCardTransferConfirmedParameters {
                timestamp: Some(timestamp.into()),
                transfer_id: Some(transfer_id.into()),
                source_card_id: Some(source_card_id.0.into()),
                installed_card_id: Some(installed_card_id.0.into()),
                target_holder: Some(card_holder_to_proto(target_holder)),
            }),
            OplogEntry::CardExpired {
                timestamp,
                card_id,
                wallet_generation,
                ..
            } => Entry::CardExpired(RawCardExpiredParameters {
                timestamp: Some(timestamp.into()),
                card_id: Some(card_id.0.into()),
                wallet_generation,
            }),
            OplogEntry::HostStreamFrame {
                parent_start_index,
                kind,
                payload,
                ..
            } => Entry::HostStreamFrame(RawHostStreamFrameParameters {
                parent_start_index: parent_start_index.as_u64(),
                kind: host_stream_kind_to_proto(kind) as i32,
                payload: Some(oplog_payload_to_proto(payload)?),
            }),
            OplogEntry::StreamRegistered {
                record, summary, ..
            } => Entry::StreamRegistered(RawDurableStreamRecordParameters {
                record: Some(oplog_payload_to_proto(record)?),
                summary: summary.map(Into::into),
            }),
            OplogEntry::ToolAttachmentControl {
                attachment,
                transition,
                ..
            } => {
                use crate::schema::IntoTypedSchemaValue as _;
                Entry::ToolAttachmentControl(
                    golem_api_grpc::proto::golem::worker::RawToolAttachmentControlParameters {
                        attachment: Some(
                            attachment
                                .into_typed_schema_value()
                                .map_err(|error| error.to_string())?
                                .try_into()?,
                        ),
                        transition: Some(
                            transition
                                .into_typed_schema_value()
                                .map_err(|error| error.to_string())?
                                .try_into()?,
                        ),
                    },
                )
            }
            OplogEntry::ToolAttachmentRead {
                observation,
                payload,
                ..
            } => {
                use crate::schema::IntoTypedSchemaValue as _;
                Entry::ToolAttachmentRead(
                    golem_api_grpc::proto::golem::worker::RawToolAttachmentReadParameters {
                        observation: Some(
                            (*observation)
                                .into_typed_schema_value()
                                .map_err(|error| error.to_string())?
                                .try_into()?,
                        ),
                        payload: payload.map(oplog_payload_to_proto).transpose()?,
                    },
                )
            }
            OplogEntry::StreamItems {
                record, summary, ..
            } => Entry::StreamItems(RawDurableStreamRecordParameters {
                record: Some(oplog_payload_to_proto(record)?),
                summary: summary.map(Into::into),
            }),
            OplogEntry::StreamTerminal {
                record, summary, ..
            } => Entry::StreamTerminal(RawDurableStreamRecordParameters {
                record: Some(oplog_payload_to_proto(record)?),
                summary: summary.map(Into::into),
            }),
            OplogEntry::StreamSession {
                record, summary, ..
            } => Entry::StreamSession(RawDurableStreamRecordParameters {
                record: Some(oplog_payload_to_proto(record)?),
                summary: summary.map(Into::into),
            }),
            OplogEntry::AwaitedRpc { record, .. } => Entry::AwaitedRpc(
                golem_api_grpc::proto::golem::worker::RawAwaitedRpcParameters {
                    record: Some(oplog_payload_to_proto(record)?),
                },
            ),
        };

        Ok(golem_api_grpc::proto::golem::worker::RawOplogEntry {
            timestamp: Some(proto_ts),
            entity_parent_start_index,
            entry: Some(entry),
        })
    }
}

impl TryFrom<golem_api_grpc::proto::golem::worker::RawOplogEntry> for OplogEntry {
    type Error = String;

    fn try_from(
        value: golem_api_grpc::proto::golem::worker::RawOplogEntry,
    ) -> Result<Self, String> {
        use golem_api_grpc::proto::golem::worker::raw_oplog_entry::Entry;

        let entity_parent_start_index = match value.entity_parent_start_index {
            Some(0) => return Err("Invalid entity parent Start index: 0".to_string()),
            Some(index) => Some(OplogIndex::from_u64(index)),
            None => None,
        };
        let timestamp: crate::model::Timestamp = value
            .timestamp
            .ok_or("Missing timestamp in RawOplogEntry")?
            .into();

        match value.entry.ok_or("Missing entry in RawOplogEntry")? {
            Entry::Create(p) => {
                let agent_id = p.agent_id.ok_or("Missing agent_id")?.try_into()?;
                let owner_kind = crate::model::agent::OwnerKind::try_from(p.owner_kind)?;
                let agent_mode: AgentMode =
                    golem_api_grpc::proto::golem::component::AgentMode::try_from(p.agent_mode)
                        .map_err(|e| format!("Invalid agent_mode: {e}"))?
                        .into();
                let component_revision: crate::model::component::ComponentRevision =
                    p.component_revision.try_into().map_err(|e: String| e)?;
                let env: Vec<(String, String)> =
                    p.env.into_iter().map(|e| (e.key, e.value)).collect();
                let environment_id = p
                    .environment_id
                    .ok_or("Missing environment_id")?
                    .try_into()?;
                let created_by = p.created_by.ok_or("Missing created_by")?.try_into()?;
                let parent = p.parent.map(|a| a.try_into()).transpose()?;
                let initial_active_plugins = p
                    .initial_active_plugins
                    .into_iter()
                    .map(|id| id.try_into())
                    .collect::<Result<std::collections::HashSet<_>, _>>()?;
                let local_agent_config = p
                    .local_agent_config
                    .into_iter()
                    .map(|bytes| crate::serialization::deserialize(&bytes))
                    .collect::<Result<Vec<_>, _>>()?;
                let instance_id = p.instance_id.ok_or("Missing instance_id")?.into();

                Ok(OplogEntry::Create {
                    timestamp,
                    parameters: Box::new(CreateParameters {
                        component_id: p.component_id.map(TryInto::try_into).transpose()?,
                        agent_type_name: p.agent_type_name.map(crate::model::agent::AgentTypeName),
                        canonical_key: p.canonical_key,
                        constructor_parameters: p.constructor_parameters,
                        agent_id,
                        owner_kind,
                        agent_mode,
                        component_revision,
                        env,
                        environment_id,
                        created_by,
                        parent,
                        component_size: p.component_size,
                        initial_total_linear_memory_size: p.initial_total_linear_memory_size,
                        initial_active_plugins,
                        local_agent_config,
                        instance_id,
                        create_request: create_request_from_proto(
                            p.create_request.ok_or("Missing create_request")?,
                        )?,
                        standalone_tool: p
                            .standalone_tool
                            .map(|bytes| crate::serialization::deserialize(&bytes))
                            .transpose()?,
                        never_live: p.never_live,
                    }),
                })
            }
            Entry::Start(p) => {
                let function_name =
                    crate::model::oplog::payload::host_functions::HostFunctionName::from(
                        p.function_name.as_str(),
                    );
                let request = p.request.map(oplog_payload_from_proto).transpose()?;
                let durable_function_type = durable_function_type_from_proto(
                    p.durable_function_type
                        .ok_or("Missing durable_function_type")?,
                )?;
                Ok(OplogEntry::Start {
                    timestamp,
                    parent_start_index: p
                        .parent_start_index
                        .map(crate::base_model::OplogIndex::from_u64),
                    function_name,
                    invocation_id: p.invocation_id.map(Into::into),
                    observational_owner: p
                        .observational_owner
                        .map(crate::base_model::OplogIndex::from_u64),
                    request,
                    durable_function_type,
                    span_started: p
                        .span_started
                        .map(raw_span_started_from_proto)
                        .transpose()?
                        .map(Box::new),
                    denial: p.denial,
                    creation_record: p
                        .creation_record
                        .map(|record| crate::serialization::deserialize(&record).map(Box::new))
                        .transpose()?,
                })
            }
            Entry::End(p) => {
                let response = p.response.map(oplog_payload_from_proto).transpose()?;
                Ok(OplogEntry::End {
                    timestamp,
                    start_index: crate::base_model::OplogIndex::from_u64(p.start_index),
                    response,
                    forced_commit: p.forced_commit,
                    span_finished: p
                        .span_finished
                        .map(raw_span_finished_from_proto)
                        .transpose()?,
                    span_attributes: p
                        .span_attributes
                        .map(raw_span_attributes_from_proto)
                        .transpose()?,
                })
            }
            Entry::Cancelled(p) => {
                let partial = p.partial.map(oplog_payload_from_proto).transpose()?;
                Ok(OplogEntry::Cancelled {
                    timestamp,
                    start_index: crate::base_model::OplogIndex::from_u64(p.start_index),
                    partial,
                    awaited_rpc_binding: p
                        .awaited_rpc_binding
                        .map(crate::base_model::OplogIndex::from_u64),
                    span_finished: p
                        .span_finished
                        .map(raw_span_finished_from_proto)
                        .transpose()?,
                })
            }
            Entry::CompletionDiscarded(p) => Ok(OplogEntry::CompletionDiscarded {
                timestamp,
                start_index: crate::base_model::OplogIndex::from_u64(p.start_index),
            }),
            Entry::CompletionDelivered(p) => Ok(OplogEntry::CompletionDelivered {
                timestamp,
                start_index: crate::base_model::OplogIndex::from_u64(p.start_index),
            }),
            Entry::FilesystemOrderingPoint(p) => Ok(OplogEntry::FilesystemOrderingPoint {
                timestamp,
                anchor: crate::base_model::OplogIndex::from_u64(p.anchor),
                point: p.point,
            }),
            Entry::AgentInvocationStarted(p) => {
                let invocation_id = p.invocation_id.ok_or("Missing invocation_id")?.into();
                let operation = Box::new(p.operation.ok_or("Missing operation")?.try_into()?);
                let payload = oplog_payload_from_proto(p.payload.ok_or("Missing payload")?)?;
                let trace_id = TraceId::from_string(p.trace_id)?;
                let invocation_context = p
                    .invocation_context
                    .into_iter()
                    .map(span_data_from_proto)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(OplogEntry::AgentInvocationStarted {
                    timestamp,
                    invocation_id,
                    operation,
                    payload,
                    trace_id,
                    trace_states: p.trace_states,
                    invocation_context,
                    wallet_pin: Box::new(invocation_wallet_pin_from_proto(
                        p.wallet_pin.ok_or("Missing wallet_pin")?,
                    )?),

                    ancestors: Box::new(p.ancestors.ok_or("Missing ancestors")?.try_into()?),
                })
            }
            Entry::AgentInvocationReturned(p) => Ok(OplogEntry::AgentInvocationReturned {
                timestamp,
                invocation_id: p.invocation_id.ok_or("Missing invocation_id")?.into(),
                result: oplog_payload_from_proto(p.result.ok_or("Missing returned value")?)?,
                method_name: p.method_name,
                component_revision: p.component_revision.try_into()?,
            }),
            Entry::AgentInvocationFinished(p) => {
                let result = match p
                    .result
                    .ok_or("Missing result")?
                    .result
                    .ok_or("Missing finished result")?
                {
                    golem_api_grpc::proto::golem::worker::raw_finished_result::Result::Payload(
                        payload,
                    ) => FinishedResult::Payload(oplog_payload_from_proto(payload)?),
                    golem_api_grpc::proto::golem::worker::raw_finished_result::Result::Returned(
                        index,
                    ) => FinishedResult::Returned(OplogIndex::from_u64(index)),
                };
                let component_revision: crate::model::component::ComponentRevision =
                    p.component_revision.try_into().map_err(|e: String| e)?;
                Ok(OplogEntry::AgentInvocationFinished {
                    timestamp,
                    invocation_id: p.invocation_id.ok_or("Missing invocation_id")?.into(),
                    result,
                    method_name: p.method_name,
                    consumed_fuel: p.consumed_fuel,
                    component_revision,
                    awaits_settlement: p.awaits_settlement,
                })
            }
            Entry::AgentInvocationFailed(p) => Ok(OplogEntry::AgentInvocationFailed {
                timestamp,
                entity_parent_start_index,
                invocation_id: p.invocation_id.ok_or("Missing invocation_id")?.into(),
                error: p.error.ok_or("Missing error")?.try_into()?,
                start_index: OplogIndex::from_u64(p.start_index),
                awaits_settlement: p.awaits_settlement,
            }),
            Entry::AgentInvocationSettled(p) => Ok(OplogEntry::AgentInvocationSettled {
                timestamp,
                invocation_id: p.invocation_id.ok_or("Missing invocation_id")?.into(),
                consumed_fuel: p.consumed_fuel,
            }),
            Entry::RpcWaiterRegistered(p) => Ok(OplogEntry::RpcWaiterRegistered {
                timestamp,
                invocation_id: p.invocation_id.ok_or("Missing invocation_id")?.into(),
                waiter_agent_id: p
                    .waiter_agent_id
                    .ok_or("Missing waiter_agent_id")?
                    .try_into()?,
                waiter_environment_id: p
                    .waiter_environment_id
                    .ok_or("Missing waiter_environment_id")?
                    .try_into()?,
                waiter_fingerprint: crate::base_model::AgentFingerprint(
                    p.waiter_fingerprint
                        .ok_or("Missing waiter_fingerprint")?
                        .into(),
                ),
            }),
            Entry::RpcWaitersWoken(p) => Ok(OplogEntry::RpcWaitersWoken {
                timestamp,
                invocation_id: p.invocation_id.ok_or("Missing invocation_id")?.into(),
            }),
            Entry::Suspend(_) => Ok(OplogEntry::Suspend { timestamp }),
            Entry::Error(p) => {
                let error: crate::model::oplog::AgentError =
                    p.error.ok_or("Missing error")?.try_into()?;
                let retry_from = OplogIndex::from_u64(p.retry_from);
                let retry_policy_state = p
                    .retry_policy_state
                    .map(|bytes| crate::serialization::deserialize(&bytes))
                    .transpose()?;
                let entry = OplogEntry::Error {
                    timestamp,
                    entity_parent_start_index,
                    kind: oplog_error_kind_from_proto(p.kind)?,
                    invocation_id: p.invocation_id.map(Into::into),
                    error,
                    retry_from,
                    retry_policy_state,
                    retry_at: p.retry_at.map(Into::into),
                    retrying_start_index: p.retrying_start_index.map(OplogIndex::from_u64),
                };
                entry.check_well_formed()?;
                Ok(entry)
            }
            Entry::RecoverySucceeded(_) => Ok(OplogEntry::RecoverySucceeded { timestamp }),
            Entry::Interrupted(_) => Ok(OplogEntry::Interrupted { timestamp }),
            Entry::Exited(_) => Ok(OplogEntry::Exited { timestamp }),
            Entry::PendingAgentInvocation(p) => {
                let invocation_id = p.invocation_id.ok_or("Missing invocation_id")?.into();
                let operation = Box::new(p.operation.ok_or("Missing operation")?.try_into()?);
                let payload = oplog_payload_from_proto(p.payload.ok_or("Missing payload")?)?;
                let trace_id = TraceId::from_string(p.trace_id)?;
                let invocation_context = p
                    .invocation_context
                    .into_iter()
                    .map(span_data_from_proto)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(OplogEntry::PendingAgentInvocation {
                    timestamp,
                    not_before: p.not_before.map(Into::into),
                    invocation_id,
                    operation,
                    payload,
                    trace_id,
                    trace_states: p.trace_states,
                    invocation_context,
                    ancestors: Box::new(p.ancestors.ok_or("Missing ancestors")?.try_into()?),
                    caller_waits: p.caller_waits,
                    creation_record: p
                        .creation_record
                        .map(|record| Box::new(InvocationCreationRecord(record))),
                })
            }
            Entry::PendingUpdate(p) => {
                let description = update_description_from_proto(
                    p.description.ok_or("Missing update description")?,
                )?;
                Ok(OplogEntry::PendingUpdate {
                    timestamp,
                    description,
                    update_attempt_index: p.update_attempt_index.map(OplogIndex::from_u64),
                    requester: Box::new(p.requester.ok_or("Missing update requester")?.try_into()?),
                })
            }
            Entry::SuccessfulUpdate(p) => {
                let target_revision: crate::model::component::ComponentRevision =
                    p.target_revision.try_into().map_err(|e: String| e)?;
                let new_active_plugins = p
                    .new_active_plugins
                    .into_iter()
                    .map(|id| id.try_into())
                    .collect::<Result<std::collections::HashSet<_>, _>>()?;
                Ok(OplogEntry::SuccessfulUpdate {
                    timestamp,
                    target_revision,
                    new_component_size: p.new_component_size,
                    new_total_linear_memory_size: p.new_total_linear_memory_size,
                    new_active_plugins,
                    snapshot_assisted_details: p
                        .snapshot_assisted_details
                        .map(|details| {
                            Ok::<_, String>(SnapshotAssistedUpdateDetails {
                                pending_update_index: OplogIndex::from_u64(
                                    details.pending_update_index,
                                ),
                                source_component_revision: details
                                    .source_component_revision
                                    .try_into()?,
                                source_revision_start_index: OplogIndex::from_u64(
                                    details.source_revision_start_index,
                                ),
                                snapshot_index: OplogIndex::from_u64(details.snapshot_index),
                            })
                        })
                        .transpose()?,
                    bootstrap: p.bootstrap.map(oplog_region_from_proto),
                })
            }
            Entry::FailedUpdate(p) => {
                let target_revision: crate::model::component::ComponentRevision =
                    p.target_revision.try_into().map_err(|e: String| e)?;
                Ok(OplogEntry::FailedUpdate {
                    timestamp,
                    target_revision,
                    details: p.details,
                    snapshot_assisted_details: p
                        .snapshot_assisted_details
                        .map(|details| {
                            Ok::<_, String>(FailedSnapshotAssistedUpdateDetails {
                                pending_update_index: OplogIndex::from_u64(
                                    details.pending_update_index,
                                ),
                                source_component_revision: details
                                    .source_component_revision
                                    .try_into()?,
                                source_revision_start_index: OplogIndex::from_u64(
                                    details.source_revision_start_index,
                                ),
                                snapshot_index: OplogIndex::from_u64(details.snapshot_index),
                            })
                        })
                        .transpose()?,
                    update_attempt_index: p.update_attempt_index.map(OplogIndex::from_u64),
                    snapshot_fault: p
                        .snapshot_fault
                        .map(raw_snapshot_fault_from_proto)
                        .transpose()?,
                    failure_class: UpdateFailureClass::from_proto_number(p.failure_class)?,
                    divergence: p
                        .divergence
                        .map(|divergence| {
                            crate::model::oplog::ReplayDivergence::try_from(divergence)
                                .map(Box::new)
                        })
                        .transpose()?,
                })
            }
            Entry::GrowMemory(p) => Ok(OplogEntry::GrowMemory {
                timestamp,
                delta: p.delta,
            }),
            Entry::MemorySizeReconciled(p) => Ok(OplogEntry::MemorySizeReconciled {
                timestamp,
                bytes: p.bytes,
            }),
            Entry::CreateResource(p) => {
                let rt = p.resource_type_id.ok_or("Missing resource_type_id")?;
                Ok(OplogEntry::CreateResource {
                    timestamp,
                    entity_parent_start_index,
                    id: AgentResourceId(p.id),
                    resource_type_id: ResourceTypeId {
                        name: rt.name,
                        owner: rt.owner,
                    },
                })
            }
            Entry::DropResource(p) => {
                let rt = p.resource_type_id.ok_or("Missing resource_type_id")?;
                Ok(OplogEntry::DropResource {
                    timestamp,
                    entity_parent_start_index,
                    id: AgentResourceId(p.id),
                    resource_type_id: ResourceTypeId {
                        name: rt.name,
                        owner: rt.owner,
                    },
                })
            }
            Entry::Log(p) => {
                let level: LogLevel =
                    golem_api_grpc::proto::golem::worker::OplogLogLevel::try_from(p.level)
                        .map_err(|_| format!("Invalid log level: {}", p.level))?
                        .into();
                Ok(OplogEntry::Log {
                    timestamp,
                    parent_start_index: p.parent_start_index.map(OplogIndex::from_u64),
                    invocation: p.invocation.map(OplogIndex::from_u64),
                    level,
                    context: p.context,
                    message: p.message,
                    trace_context: p.trace_context.map(TryInto::try_into).transpose()?,
                })
            }
            Entry::Restart(_) => Ok(OplogEntry::Restart { timestamp }),
            Entry::Resumed(p) => Ok(OplogEntry::Resumed {
                timestamp,
                requester: optional_requester(p.requester)?,
            }),
            Entry::ActivatePlugin(p) => {
                let installation_id = p
                    .installation_id
                    .ok_or("Missing installation_id")?
                    .try_into()?;
                Ok(OplogEntry::ActivatePlugin {
                    timestamp,
                    installation_id,
                    requester: Box::new(
                        p.requester
                            .ok_or("Missing activation requester")?
                            .try_into()?,
                    ),
                })
            }
            Entry::DeactivatePlugin(p) => {
                let installation_id = p
                    .installation_id
                    .ok_or("Missing installation_id")?
                    .try_into()?;
                Ok(OplogEntry::DeactivatePlugin {
                    timestamp,
                    installation_id,
                    requester: Box::new(
                        p.requester
                            .ok_or("Missing deactivation requester")?
                            .try_into()?,
                    ),
                })
            }
            Entry::Revert(p) => {
                let region = p.dropped_region.ok_or("Missing dropped_region")?;
                Ok(OplogEntry::Revert {
                    timestamp,
                    dropped_region: crate::model::regions::OplogRegion {
                        start: OplogIndex::from_u64(region.start),
                        end: OplogIndex::from_u64(region.end),
                    },
                    restored_revision: p.restored_revision.try_into()?,
                    requester: Box::new(p.requester.ok_or("Missing revert requester")?.try_into()?),
                })
            }
            Entry::SimulatedCrash(p) => Ok(OplogEntry::SimulatedCrash {
                timestamp,
                requester: Box::new(
                    p.requester
                        .ok_or("Missing simulated crash requester")?
                        .try_into()?,
                ),
            }),
            Entry::ResumeRequested(p) => Ok(OplogEntry::ResumeRequested {
                timestamp,
                requester: Box::new(p.requester.ok_or("Missing resume requester")?.try_into()?),
            }),
            Entry::CancelPendingInvocation(p) => {
                let invocation_id = p.invocation_id.ok_or("Missing invocation_id")?.into();
                Ok(OplogEntry::CancelPendingInvocation {
                    timestamp,
                    invocation_id,
                    requester: optional_requester(p.requester)?,
                    removal_reason: p
                        .removal_reason
                        .map(removal_reason_from_proto)
                        .transpose()?,
                })
            }
            Entry::BeginRemoteTransaction(p) => {
                let transaction_id = crate::model::TransactionId::from(p.transaction_id);
                let original_begin_index = OplogIndex::from_u64(p.original_begin_index);
                Ok(OplogEntry::BeginRemoteTransaction {
                    timestamp,
                    transaction_id,
                    original_begin_index,
                })
            }
            Entry::PreCommitRemoteTransaction(p) => Ok(OplogEntry::PreCommitRemoteTransaction {
                timestamp,
                begin_index: OplogIndex::from_u64(p.begin_index),
            }),
            Entry::PreRollbackRemoteTransaction(p) => {
                Ok(OplogEntry::PreRollbackRemoteTransaction {
                    timestamp,
                    begin_index: OplogIndex::from_u64(p.begin_index),
                })
            }
            Entry::CommittedRemoteTransaction(p) => Ok(OplogEntry::CommittedRemoteTransaction {
                timestamp,
                begin_index: OplogIndex::from_u64(p.begin_index),
            }),
            Entry::RolledBackRemoteTransaction(p) => Ok(OplogEntry::RolledBackRemoteTransaction {
                timestamp,
                begin_index: OplogIndex::from_u64(p.begin_index),
            }),
            Entry::Snapshot(p) => {
                let state = match p.state.ok_or("Missing snapshot state")? {
                    raw_snapshot_parameters::State::Application(application) => {
                        SnapshotState::Application {
                            data: oplog_payload_from_proto(
                                application.data.ok_or("Missing snapshot data")?,
                            )?,
                            mime_type: application.mime_type,
                        }
                    }
                    raw_snapshot_parameters::State::RuntimeImage(image) => {
                        SnapshotState::RuntimeImage {
                            payload: oplog_payload_from_proto(
                                image.payload.ok_or("Missing runtime image payload")?,
                            )?,
                            size: image.size,
                            base: image.base.ok_or("Missing runtime image base")?.try_into()?,
                            binding: Box::new(
                                image
                                    .binding
                                    .ok_or("Missing runtime image binding")?
                                    .try_into()?,
                            ),
                            digest: Box::new(
                                image
                                    .digest
                                    .ok_or("Missing runtime image digest")?
                                    .try_into()?,
                            ),
                        }
                    }
                };
                Ok(OplogEntry::Snapshot {
                    timestamp,
                    state,
                    active_cards: p
                        .active_cards
                        .into_iter()
                        .map(|card| deserialize_stored_card(&card, "active card"))
                        .collect::<Result<Vec<_>, _>>()?,
                    wallet_generation: p.wallet_generation,
                    filesystem_snapshot: p
                        .filesystem_snapshot
                        .map(|name| name.parse())
                        .transpose()?,
                    bootstrap: p.bootstrap.map(oplog_region_from_proto),
                })
            }
            Entry::SnapshotConfirmed(p) => Ok(OplogEntry::SnapshotConfirmed {
                timestamp,
                filesystem_snapshot: p.filesystem_snapshot.parse()?,
            }),
            Entry::PeriodicSnapshotRejections(p) => {
                let entry = OplogEntry::PeriodicSnapshotRejections {
                    timestamp,
                    fingerprint: crate::model::AgentFingerprint(
                        p.fingerprint.ok_or("Missing fingerprint")?.into(),
                    ),
                    indexes: p.indexes.into_iter().map(OplogIndex::from_u64).collect(),
                };
                entry.check_well_formed()?;
                Ok(entry)
            }
            Entry::InvocationCancelRequested(p) => Ok(OplogEntry::InvocationCancelRequested {
                timestamp,
                invocation_id: p.invocation_id.ok_or("Missing invocation_id")?.into(),
                entity_parent_start_index,
            }),
            Entry::InvocationCancelDelivered(p) => Ok(OplogEntry::InvocationCancelDelivered {
                timestamp,
                invocation_id: p.invocation_id.ok_or("Missing invocation_id")?.into(),
                entity_parent_start_index,
            }),
            Entry::SpanClosed(p) => Ok(OplogEntry::SpanClosed {
                timestamp,
                entity_parent_start_index,
                resource_start_index: p
                    .resource_start_index
                    .map(crate::base_model::OplogIndex::from_u64),
                span_finished: raw_span_finished_from_proto(
                    p.span_finished.ok_or("Missing span_finished")?,
                )?,
            }),
            Entry::OplogProcessorCheckpoint(p) => {
                let installation_id = p
                    .installation_id
                    .ok_or("Missing installation_id")?
                    .try_into()?;
                let target_agent_id = p
                    .target_agent_id
                    .ok_or("Missing target_agent_id")?
                    .try_into()?;
                Ok(OplogEntry::OplogProcessorCheckpoint {
                    timestamp,
                    installation_id,
                    source_component_revision: p.source_component_revision.try_into()?,
                    target_agent_id,
                    confirmed_up_to: OplogIndex::from_u64(p.confirmed_up_to),
                    sending_up_to: OplogIndex::from_u64(p.sending_up_to),
                    last_batch_start: OplogIndex::from_u64(p.last_batch_start),
                    delivery: p.delivery,
                })
            }
            Entry::SetRetryPolicy(p) => {
                let policy: crate::model::retry_policy::NamedRetryPolicy =
                    p.policy.ok_or("Missing policy")?.try_into()?;
                Ok(OplogEntry::SetRetryPolicy {
                    timestamp,
                    entity_parent_start_index,
                    invocation_id: p.invocation_id.map(Into::into),
                    policy: Box::new(policy),
                })
            }
            Entry::RemoveRetryPolicy(p) => Ok(OplogEntry::RemoveRetryPolicy {
                timestamp,
                entity_parent_start_index,
                invocation_id: p.invocation_id.map(Into::into),
                name: p.name,
            }),
            Entry::CardRevoked(p) => Ok(OplogEntry::CardRevoked {
                timestamp: p.timestamp.map(Into::into).unwrap_or(timestamp),
                entity_parent_start_index,
                queued_event_index: OplogIndex::from_u64(p.queued_event_index),
                card_id: CardId(p.card_id.ok_or("Missing card_id")?.into()),
                wallet_generation: p.wallet_generation,
            }),
            Entry::CardEventQueued(p) => Ok(OplogEntry::CardEventQueued {
                timestamp: p.timestamp.map(Into::into).unwrap_or(timestamp),
                entity_parent_start_index,
                event: Box::new(raw_queued_card_event_from_proto(
                    p.event.ok_or("Missing event")?,
                )?),
            }),
            Entry::CardInstalled(p) => Ok(OplogEntry::CardInstalled {
                timestamp: p.timestamp.map(Into::into).unwrap_or(timestamp),
                entity_parent_start_index,
                queued_event_index: p.queued_event_index.map(OplogIndex::from_u64),
                card: Box::new(deserialize_stored_card(&p.card, "installed card")?),
                wallet_generation: p.wallet_generation,
            }),
            Entry::CardInstallFailed(p) => Ok(OplogEntry::CardInstallFailed {
                timestamp: p.timestamp.map(Into::into).unwrap_or(timestamp),
                entity_parent_start_index,
                queued_event_index: OplogIndex::from_u64(p.queued_event_index),
                card_id: CardId(p.card_id.ok_or("Missing card_id")?.into()),
                reason: raw_card_install_failure_from_proto(
                    golem_api_grpc::proto::golem::worker::RawCardInstallFailure::try_from(p.reason)
                        .map_err(|e| format!("Invalid raw card install failure: {e}"))?,
                )?,
            }),
            Entry::SecretStandInCreated(p) => Ok(OplogEntry::SecretStandInCreated {
                timestamp: p.timestamp.map(Into::into).unwrap_or(timestamp),
                mapping: crate::serialization::decode(&p.mapping)
                    .map_err(|_| "Invalid secret stand-in mapping".to_string())?,
            }),
            Entry::WebhookCreated(p) => Ok(OplogEntry::WebhookCreated {
                timestamp,
                number: p.number,
                kind: crate::serialization::decode(&p.kind)
                    .map_err(|_| "Invalid webhook kind".to_string())?,
                options: crate::serialization::decode(&p.options)
                    .map_err(|_| "Invalid webhook options".to_string())?,
                creation_card: p
                    .creation_card
                    .map(|card| {
                        deserialize_stored_card(&card, "webhook creation card").map(Box::new)
                    })
                    .transpose()?,
            }),
            Entry::PromiseCreated(p) => Ok(OplogEntry::PromiseCreated {
                timestamp,
                number: p.number,
                schema: oplog_payload_from_proto(p.schema.ok_or("Missing schema")?)?,
                creating_invocation_id: p
                    .creating_invocation_id
                    .ok_or("Missing creating_invocation_id")?
                    .into(),
                creation_card: p
                    .creation_card
                    .map(|card| {
                        deserialize_stored_card(&card, "promise creation card").map(Box::new)
                    })
                    .transpose()?,
            }),
            Entry::WebhookClosed(p) => Ok(OplogEntry::WebhookClosed {
                timestamp,
                number: p.number,
            }),
            Entry::PromiseCompleted(p) => Ok(OplogEntry::PromiseCompleted {
                timestamp,
                number: p.number,
                value: oplog_payload_from_proto(p.value.ok_or("Missing value")?)?,
            }),
            Entry::WebhookGate(p) => Ok(OplogEntry::WebhookGate {
                timestamp,
                number: p.number,
                open: p.open,
            }),
            Entry::CardDerived(p) => Ok(OplogEntry::CardDerived {
                timestamp: p.timestamp.map(Into::into).unwrap_or(timestamp),
                entity_parent_start_index,
                card: Box::new(deserialize_stored_card(&p.card, "derived card")?),
                wallet_generation: p.wallet_generation,
                transfer_id: p.transfer_id.map(Into::into),
            }),
            Entry::CardTransferStarted(p) => Ok(OplogEntry::CardTransferStarted {
                timestamp: p.timestamp.map(Into::into).unwrap_or(timestamp),
                entity_parent_start_index,
                transfer_id: p.transfer_id.ok_or("Missing transfer_id")?.into(),
                card_id: CardId(p.card_id.ok_or("Missing card_id")?.into()),
                source_holder: card_holder_from_proto(
                    p.source_holder.ok_or("Missing source_holder")?,
                )?,
                target_holder: card_holder_from_proto(
                    p.target_holder.ok_or("Missing target_holder")?,
                )?,
                source_wallet_generation: p.source_wallet_generation,
            }),
            Entry::CardTransferred(p) => {
                let installed_card_id = CardId(
                    p.installed_card_id
                        .ok_or("Missing installed_card_id")?
                        .into(),
                );
                let card = deserialize_stored_card(&p.card, "transferred card")?;
                if card.card_id() != installed_card_id {
                    return Err(
                        "Transferred card payload does not match installed_card_id".to_string()
                    );
                }
                Ok(OplogEntry::CardTransferred {
                    timestamp: p.timestamp.map(Into::into).unwrap_or(timestamp),
                    entity_parent_start_index,
                    transfer_id: p.transfer_id.ok_or("Missing transfer_id")?.into(),
                    source_card_id: CardId(
                        p.source_card_id.ok_or("Missing source_card_id")?.into(),
                    ),
                    installed_card_id,
                    target_holder: card_holder_from_proto(
                        p.target_holder.ok_or("Missing target_holder")?,
                    )?,
                    card: Box::new(card),
                    target_wallet_generation: p.target_wallet_generation,
                })
            }
            Entry::CardRevokedCascade(p) => Ok(OplogEntry::CardRevokedCascade {
                timestamp: p.timestamp.map(Into::into).unwrap_or(timestamp),
                entity_parent_start_index,
                revoked_card_ids: p
                    .revoked_card_ids
                    .into_iter()
                    .map(|id| CardId(id.into()))
                    .collect(),
                affected_wallets: p
                    .affected_wallets
                    .into_iter()
                    .map(card_holder_from_proto)
                    .collect::<Result<Vec<_>, _>>()?,
                local_wallet_generation: p.local_wallet_generation,
            }),
            Entry::CardTransferConfirmed(p) => Ok(OplogEntry::CardTransferConfirmed {
                timestamp: p.timestamp.map(Into::into).unwrap_or(timestamp),
                entity_parent_start_index,
                transfer_id: p.transfer_id.ok_or("Missing transfer_id")?.into(),
                source_card_id: CardId(p.source_card_id.ok_or("Missing source_card_id")?.into()),
                installed_card_id: CardId(
                    p.installed_card_id
                        .ok_or("Missing installed_card_id")?
                        .into(),
                ),
                target_holder: card_holder_from_proto(
                    p.target_holder.ok_or("Missing target_holder")?,
                )?,
            }),
            Entry::CardExpired(p) => Ok(OplogEntry::CardExpired {
                timestamp: p.timestamp.map(Into::into).unwrap_or(timestamp),
                entity_parent_start_index,
                card_id: CardId(p.card_id.ok_or("Missing card_id")?.into()),
                wallet_generation: p.wallet_generation,
            }),
            Entry::HostStreamFrame(p) => Ok(OplogEntry::HostStreamFrame {
                timestamp,
                parent_start_index: crate::base_model::OplogIndex::from_u64(p.parent_start_index),
                kind: host_stream_kind_from_proto(p.kind)?,
                payload: oplog_payload_from_proto(p.payload.ok_or("Missing payload")?)?,
            }),
            Entry::StreamRegistered(p) => Ok(OplogEntry::StreamRegistered {
                timestamp,
                entity_parent_start_index,
                summary: p.summary.map(TryInto::try_into).transpose()?,
                record: oplog_payload_from_proto(p.record.ok_or("Missing record")?)?,
            }),
            Entry::ToolAttachmentControl(p) => {
                let (attachment, transition) = decode_attachment_control(
                    &p.attachment.ok_or("Missing attachment")?.try_into()?,
                    &p.transition.ok_or("Missing transition")?.try_into()?,
                )?;
                Ok(OplogEntry::ToolAttachmentControl {
                    timestamp,
                    entity_parent_start_index,
                    attachment,
                    transition,
                })
            }
            Entry::ToolAttachmentRead(p) => {
                let observation = decode_attachment_observation(
                    &p.observation.ok_or("Missing observation")?.try_into()?,
                )?;
                observation
                    .validate_payload_presence(p.payload.is_some())
                    .map_err(|error| format!("Invalid attachment read payload: {error:?}"))?;
                Ok(OplogEntry::ToolAttachmentRead {
                    timestamp,
                    entity_parent_start_index,
                    observation: Box::new(observation),
                    payload: p.payload.map(oplog_payload_from_proto).transpose()?,
                })
            }
            Entry::StreamItems(p) => Ok(OplogEntry::StreamItems {
                timestamp,
                entity_parent_start_index,
                summary: p.summary.map(TryInto::try_into).transpose()?,
                record: oplog_payload_from_proto(p.record.ok_or("Missing record")?)?,
            }),
            Entry::StreamTerminal(p) => Ok(OplogEntry::StreamTerminal {
                timestamp,
                entity_parent_start_index,
                summary: p.summary.map(TryInto::try_into).transpose()?,
                record: oplog_payload_from_proto(p.record.ok_or("Missing record")?)?,
            }),
            Entry::StreamSession(p) => Ok(OplogEntry::StreamSession {
                timestamp,
                entity_parent_start_index,
                summary: p.summary.map(TryInto::try_into).transpose()?,
                record: oplog_payload_from_proto(p.record.ok_or("Missing record")?)?,
            }),
            Entry::AwaitedRpc(p) => Ok(OplogEntry::AwaitedRpc {
                timestamp,
                record: oplog_payload_from_proto(p.record.ok_or("Missing awaited RPC record")?)?,
            }),
        }
    }
}

fn create_request_to_proto(
    value: CreateRequest,
) -> golem_api_grpc::proto::golem::worker::RawCreateRequest {
    use golem_api_grpc::proto::golem::worker::RawCreateRequestKind;

    let CreateRequest {
        kind,
        idempotency_key,
        caller,
        trace_id,
        trace_states,
        invocation_context,
        ancestors,
    } = value;
    golem_api_grpc::proto::golem::worker::RawCreateRequest {
        kind: match kind {
            CreateRequestKind::GetOrCreate => RawCreateRequestKind::GetOrCreate,
            CreateRequestKind::Exclusive => RawCreateRequestKind::Exclusive,
            CreateRequestKind::Unkeyed => RawCreateRequestKind::Unkeyed,
            CreateRequestKind::Fork => RawCreateRequestKind::Fork,
        } as i32,
        idempotency_key: idempotency_key.map(Into::into),
        caller: Some(caller.into()),
        trace_id: trace_id.to_string(),
        trace_states,
        invocation_context: invocation_context
            .into_iter()
            .map(span_data_to_proto)
            .collect(),
        ancestors: Some((&ancestors).into()),
    }
}

fn create_request_from_proto(
    value: golem_api_grpc::proto::golem::worker::RawCreateRequest,
) -> Result<CreateRequest, String> {
    use golem_api_grpc::proto::golem::worker::RawCreateRequestKind;

    let kind = match RawCreateRequestKind::try_from(value.kind)
        .map_err(|e| format!("Invalid create request kind: {e}"))?
    {
        RawCreateRequestKind::GetOrCreate => CreateRequestKind::GetOrCreate,
        RawCreateRequestKind::Exclusive => CreateRequestKind::Exclusive,
        RawCreateRequestKind::Unkeyed => CreateRequestKind::Unkeyed,
        RawCreateRequestKind::Fork => CreateRequestKind::Fork,
    };
    Ok(CreateRequest {
        kind,
        idempotency_key: value.idempotency_key.map(Into::into),
        caller: value
            .caller
            .ok_or("Missing create request caller")?
            .try_into()?,
        trace_id: TraceId::from_string(value.trace_id)?,
        trace_states: value.trace_states,
        invocation_context: value
            .invocation_context
            .into_iter()
            .map(span_data_from_proto)
            .collect::<Result<Vec<_>, _>>()?,
        ancestors: value
            .ancestors
            .ok_or("Missing create request ancestors")?
            .try_into()?,
    })
}

/// The optional requester of an entry that an internal effect writes without one.
fn optional_requester(
    requester: Option<golem_api_grpc::proto::golem::component::Caller>,
) -> Result<Option<Box<crate::model::caller::Caller>>, String> {
    requester
        .map(|requester| requester.try_into().map(Box::new))
        .transpose()
}
