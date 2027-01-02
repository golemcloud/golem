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
use golem_common::model::oplog::OplogEntry as M;

golem_common::oplog_entry_metadata!(generate_entry_conversion;
from (oplog::OplogEntry => golem_common::model::oplog::OplogEnrichmentEntry)
before (value) {}
{
    Create { override (oplog::OplogEntry::Create(params)) => Ok(Self::CreateProjection {
        timestamp: timestamp_from_datetime(params.timestamp),
        parameters: Box::new(golem_common::model::oplog::CreateProjectionParameters {
            agent_id: golem_component_host::agent::decode_agent_id(params.agent_id),
            agent_type_name: params.agent_type_name.map(golem_common::model::agent::AgentTypeName),
            owner_kind: match params.owner_kind {
                oplog::OwnerKind::ComponentAgent => {
                    golem_common::model::agent::OwnerKind::ComponentAgent
                }
                oplog::OwnerKind::OplogProcessor => {
                    golem_common::model::agent::OwnerKind::OplogProcessor
                }
                oplog::OwnerKind::StandaloneTool => {
                    golem_common::model::agent::OwnerKind::StandaloneTool
                }
            },
            agent_mode: match params.agent_mode {
                oplog::AgentMode::Durable => golem_common::model::agent::AgentMode::Durable,
                oplog::AgentMode::Ephemeral => {
                    golem_common::model::agent::AgentMode::Ephemeral
                }
            },
            component_revision:
                golem_common::model::component::ComponentRevision::try_from(
                    params.component_revision,
                )
                .map_err(|e| e.to_string())?,
            env: params.env,
            environment_id: EnvironmentId::from(uuid::Uuid::from_u64_pair(
                params.environment_id.uuid.high_bits,
                params.environment_id.uuid.low_bits,
            )),
            created_by: golem_common::model::account::AccountId::from(
                uuid::Uuid::from_u64_pair(
                    params.created_by.uuid.high_bits,
                    params.created_by.uuid.low_bits,
                ),
            ),
            parent: params.parent.map(golem_component_host::agent::decode_agent_id),
            component_size: params.component_size,
            initial_total_linear_memory_size: params.initial_total_linear_memory_size,
            initial_active_plugins: params
                .initial_active_plugins
                .into_iter()
                .map(|v| golem_common::base_model::component::PluginInstallationId(uuid::Uuid::from_u64_pair(v.uuid.high_bits, v.uuid.low_bits)))
                .collect(),
            local_agent_config: params.local_agent_config.into_iter().map(|entry| {
                Ok(golem_common::model::agent::UntypedAgentConfigEntry {
                    path: entry.path,
                    value: decode_untyped_schema_value(entry.value)?,
                })
            }).collect::<Result<_, String>>()?,
            instance_id: uuid::Uuid::from_u64_pair(
                params.instance_id.high_bits,
                params.instance_id.low_bits,
            ),
            never_live: params.never_live,
            standalone_tool: params.standalone_tool.map(|tool| {
                Ok::<_, String>(golem_common::model::oplog::PublicStandaloneToolInvocation {
                    tool_name: tool.tool_name.try_into()?,
                    command_path: tool.command_path,
                    invocation_id: golem_common::model::InvocationId(tool.invocation_id.into()),
                    caller: PublicCaller::new(&requester_from_wit(&tool.caller)?, golem_common::model::caller::ClaimVisibility::Hidden),
                })
            }).transpose()?,
        }),
    }) }
    Start { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        parent_start_index: params
        .parent_start_index
        .map(golem_common::base_model::OplogIndex::from_u64),
        function_name: golem_common::model::oplog::payload::host_functions::HostFunctionName::from(
            params.function_name.as_str(),
        ),
        invocation_id: params.invocation_id.map(durable_invocation_id_from_wit),
        observational_owner: params
        .observational_owner
        .map(golem_common::base_model::OplogIndex::from_u64),
        request: params.request.map(oplog_payload_from_wit),
        durable_function_type: params.durable_function_type.into(),
        span_started: params.span_started.map(|span| raw_span_started_from_wit(span).map(Box::new)).transpose()?,
        denial: params.denial,
        creation_record: params.creation_record.map(|record| golem_common::serialization::deserialize(&record).map(Box::new)).transpose()?,
        tool_contract: params.tool_contract.map(golem_common::base_model::OplogIndex::from_u64).map(Box::new),
    } }
    End { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        start_index: golem_common::base_model::OplogIndex::from_u64(params.start_index),
        response: params.response.map(oplog_payload_from_wit),
        forced_commit: params.forced_commit,
        span_finished: params.span_finished.map(raw_span_finished_from_wit).transpose()?,
        span_attributes: params.span_attributes.map(raw_span_attributes_from_wit).transpose()?,
        tool_contract: params.tool_contract.map(golem_common::base_model::OplogIndex::from_u64),
    } }
    Cancelled { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        start_index: golem_common::base_model::OplogIndex::from_u64(params.start_index),
        partial: params.partial.map(oplog_payload_from_wit),
        span_finished: params.span_finished.map(raw_span_finished_from_wit).transpose()?,
        awaited_rpc_binding: params.awaited_rpc_binding.map(golem_common::base_model::OplogIndex::from_u64),
    } }
    AgentInvocationStarted { override (oplog::OplogEntry::AgentInvocationStarted(params)) => {
                    let trace_id = golem_common::model::invocation_context::TraceId::from_string(
                        &params.trace_id,
                    )?;
                    let invocation_context = params
                        .invocation_context
                        .into_iter()
                        .map(golem_common::model::oplog::SpanData::try_from)
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok(M::AgentInvocationStarted {
                        timestamp: timestamp_from_datetime(params.timestamp),
                        invocation_id: uuid::Uuid::from(params.invocation_id).into(),
                        operation: Box::new(params.operation.try_into()?),
                        payload: oplog_payload_from_wit(params.payload),
                        trace_id,
                        trace_states: params.trace_states,
                        invocation_context,
                        wallet_pin: Box::new(invocation_wallet_pin_from_wit(params.wallet_pin)?),
                        ancestors: Box::new(invocation_ancestors_from_wit(params.ancestors)),
                    })
                } }
    AgentInvocationReturned { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        invocation_id: uuid::Uuid::from(params.invocation_id).into(),
        result: oplog_payload_from_wit(params.result),
        method_name: params.method_name,
        component_revision: params.component_revision.try_into()?,
    } }
    AgentInvocationFinished { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        invocation_id: uuid::Uuid::from(params.invocation_id).into(),
        result: match params.result {
            oplog::FinishedResult::Payload(payload) => golem_common::model::oplog::FinishedResult::Payload(oplog_payload_from_wit(payload)),
            oplog::FinishedResult::Returned(index) => golem_common::model::oplog::FinishedResult::Returned(golem_common::model::OplogIndex::from_u64(index)),
        },
        method_name: params.method_name,
        consumed_fuel: params.consumed_fuel,
        component_revision: params
        .component_revision
        .try_into()
        .map_err(|e: String| e)?,
        awaits_settlement: params.awaits_settlement,
        tool_contract: params.tool_contract.map(golem_common::base_model::OplogIndex::from_u64),
    } }
    AgentInvocationFailed { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        entity_parent_start_index: None,
        invocation_id: uuid::Uuid::from(params.invocation_id).into(),
        error: params.error.into(),
        start_index: golem_common::model::OplogIndex::from_u64(params.start_index),
        awaits_settlement: params.awaits_settlement,
    } }
    AgentInvocationSettled { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        invocation_id: uuid::Uuid::from(params.invocation_id).into(),
        consumed_fuel: params.consumed_fuel,
    } }
    Suspend { record (ts) {
        timestamp: timestamp_from_datetime(ts.timestamp),
    } }
    Error { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        entity_parent_start_index: None,
        kind: params.kind.into(),
        invocation_id: params.invocation_id.map(|id| uuid::Uuid::from(id).into()),
        error: params.error.into(),
        retry_from: golem_common::model::OplogIndex::from_u64(params.retry_from),
        retry_policy_state: params.retry_policy_state.map(|s| {
            let internal: golem_common::model::RetryPolicyState = s.into();
            internal
        }),
        retry_at: params.retry_at.map(timestamp_from_datetime),
        retrying_start_index: params
            .retrying_start_index
            .map(golem_common::model::OplogIndex::from_u64),
    } }
    RecoverySucceeded { record (ts) {
        timestamp: timestamp_from_datetime(ts.timestamp),
    } }
    Interrupted { record (ts) {
        timestamp: timestamp_from_datetime(ts.timestamp),
    } }
    Exited { record (ts) {
        timestamp: timestamp_from_datetime(ts.timestamp),
    } }
    PendingAgentInvocation { override (oplog::OplogEntry::PendingAgentInvocation(params)) => {
                    let trace_id = golem_common::model::invocation_context::TraceId::from_string(
                        &params.trace_id,
                    )?;
                    let invocation_context = params
                        .invocation_context
                        .into_iter()
                        .map(golem_common::model::oplog::SpanData::try_from)
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok(M::PendingAgentInvocation {
                        timestamp: timestamp_from_datetime(params.timestamp),
                        not_before: params.not_before.map(timestamp_from_datetime),
                        invocation_id: uuid::Uuid::from(params.invocation_id).into(),
                        operation: Box::new(params.operation.try_into()?),
                        payload: oplog_payload_from_wit(params.payload),
                        trace_id,
                        trace_states: params.trace_states,
                        invocation_context,
                        ancestors: Box::new(invocation_ancestors_from_wit(params.ancestors)),
                        caller_waits: params.caller_waits,
                        creation_record: params
                            .creation_record
                            .map(|record| Box::new(golem_common::base_model::InvocationCreationRecord(record))),
                    })
                } }
    PendingUpdate { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        description: params.description.try_into()?,
        update_attempt_index: params
        .update_attempt_index
        .map(golem_common::model::oplog::OplogIndex::from_u64),
        requester: Box::new(requester_from_wit(&params.requester)?),
    } }
    SuccessfulUpdate { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        target_revision: golem_common::model::component::ComponentRevision::try_from(
            params.target_revision,
        )
        .map_err(|e| e.to_string())?,
        new_component_size: params.new_component_size,
        new_total_linear_memory_size: None,
        new_active_plugins: params
        .new_active_plugins
        .into_iter()
        .map(|v| golem_common::base_model::component::PluginInstallationId(uuid::Uuid::from_u64_pair(v.uuid.high_bits, v.uuid.low_bits)))
        .collect(),
        snapshot_assisted_details: params
        .snapshot_assisted_details
        .map(|details| {
            Ok::<_, String>(
                golem_common::model::oplog::SnapshotAssistedUpdateDetails {
                    pending_update_index: golem_common::model::oplog::OplogIndex::from_u64(
                        details.pending_update_index,
                    ),
                    source_component_revision: details
                        .source_component_revision
                        .try_into()?,
                    source_revision_start_index: golem_common::model::oplog::OplogIndex::from_u64(
                        details.source_revision_start_index,
                    ),
                    snapshot_index: golem_common::model::oplog::OplogIndex::from_u64(details.snapshot_index),
                },
            )
        })
        .transpose()?,
        bootstrap: params.bootstrap.map(oplog_region_from_wit),
    } }
    FailedUpdate { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        target_revision: golem_common::model::component::ComponentRevision::try_from(
            params.target_revision,
        )
        .map_err(|e| e.to_string())?,
        details: params.details,
        update_attempt_index: params
        .update_attempt_index
        .map(golem_common::model::oplog::OplogIndex::from_u64),
        snapshot_assisted_details: params
            .snapshot_assisted_details
            .map(|details| {
                Ok::<_, String>(golem_common::model::oplog::FailedSnapshotAssistedUpdateDetails {
                    pending_update_index: golem_common::model::oplog::OplogIndex::from_u64(details.pending_update_index),
                    source_component_revision: golem_common::model::component::ComponentRevision::try_from(details.source_component_revision)
                        .map_err(|e| e.to_string())?,
                    source_revision_start_index: golem_common::model::oplog::OplogIndex::from_u64(details.source_revision_start_index),
                    snapshot_index: golem_common::model::oplog::OplogIndex::from_u64(details.snapshot_index),
                })
            })
            .transpose()?,
        // The WIT record of a failed update has no snapshot fault.
        snapshot_fault: None,
        failure_class: update_failure_class_from_wit(params.failure_class),
        divergence: params
            .divergence
            .map(|divergence| replay_divergence_from_wit(divergence).map(Box::new))
            .transpose()?,
    } }
    GrowMemory { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        delta: params.delta,
    } }
    MemorySizeReconciled { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        bytes: params.bytes,
    } }
    CreateResource { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        entity_parent_start_index: None,
        id: golem_common::model::oplog::AgentResourceId(params.id),
        resource_type_id: golem_common::resource_runtime::ResourceTypeId {
            name: params.resource_type_id.name,
            owner: params.resource_type_id.owner,
        },
    } }
    DropResource { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        entity_parent_start_index: None,
        id: golem_common::model::oplog::AgentResourceId(params.id),
        resource_type_id: golem_common::resource_runtime::ResourceTypeId {
            name: params.resource_type_id.name,
            owner: params.resource_type_id.owner,
        },
    } }
    Log { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        parent_start_index: params
        .parent_start_index
        .map(golem_common::base_model::OplogIndex::from_u64),
        invocation: params
        .invocation
        .map(golem_common::base_model::OplogIndex::from_u64),
        level: params.level.into(),
        context: params.context,
        message: params.message,
        trace_context: params
        .trace_context
        .map(log_trace_context_from_wit)
        .transpose()?,
    } }
    Restart { record (ts) {
        timestamp: timestamp_from_datetime(ts.timestamp),
    } }
    Resumed { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        requester: optional_requester_from_wit(params.requester.as_deref())?,
    } }
    ActivatePlugin { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        installation_id: golem_common::base_model::component::PluginInstallationId(
            uuid::Uuid::from_u64_pair(params.installation_id.uuid.high_bits, params.installation_id.uuid.low_bits),
        ),
        requester: Box::new(requester_from_wit(&params.requester)?),
    } }
    DeactivatePlugin { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        installation_id: golem_common::base_model::component::PluginInstallationId(
            uuid::Uuid::from_u64_pair(params.installation_id.uuid.high_bits, params.installation_id.uuid.low_bits),
        ),
        requester: Box::new(requester_from_wit(&params.requester)?),
    } }
    Revert { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        dropped_region: golem_common::model::regions::OplogRegion {
            start: golem_common::model::OplogIndex::from_u64(params.dropped_region.start),
            end: golem_common::model::OplogIndex::from_u64(params.dropped_region.end),
        },
        restored_revision: params
        .restored_revision
        .try_into()
        .map_err(|e: String| e)?,
        requester: Box::new(requester_from_wit(&params.requester)?),
    } }
    CancelPendingInvocation { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        invocation_id: uuid::Uuid::from(params.invocation_id).into(),
        requester: optional_requester_from_wit(params.requester.as_deref())?,
        removal_reason: params.removal_reason.map(Into::into),
    } }
    BeginRemoteTransaction { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        transaction_id: golem_common::model::TransactionId::from(params.transaction_id),
        original_begin_index: golem_common::model::OplogIndex::from_u64(params.original_begin_index),
    } }
    PreCommitRemoteTransaction { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        begin_index: golem_common::model::OplogIndex::from_u64(params.begin_index),
    } }
    PreRollbackRemoteTransaction { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        begin_index: golem_common::model::OplogIndex::from_u64(params.begin_index),
    } }
    CommittedRemoteTransaction { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        begin_index: golem_common::model::OplogIndex::from_u64(params.begin_index),
    } }
    RolledBackRemoteTransaction { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        begin_index: golem_common::model::OplogIndex::from_u64(params.begin_index),
    } }
    Snapshot { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        data: oplog_payload_from_wit(params.data),
        mime_type: params.mime_type,
        active_cards: params
        .active_cards
        .into_iter()
        .map(|card| serde_json::from_slice(&card).map_err(|err| err.to_string()))
        .collect::<Result<Vec<_>, _>>()?,
        wallet_generation: params.wallet_generation,
        filesystem_snapshot: params
        .filesystem_snapshot
        .map(|name| name.parse())
        .transpose()?,
        bootstrap: params.bootstrap.map(oplog_region_from_wit),
        parked_invocations: params.parked_invocations,
    } }
    OplogProcessorCheckpoint { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        installation_id: golem_common::base_model::component::PluginInstallationId(
            uuid::Uuid::from_u64_pair(params.installation_id.uuid.high_bits, params.installation_id.uuid.low_bits),
        ),
        source_component_revision: params.source_component_revision.try_into()?,
        target_agent_id: golem_component_host::agent::decode_agent_id(params.target_agent_id),
        confirmed_up_to: golem_common::model::OplogIndex::from_u64(
            params.confirmed_up_to,
        ),
        sending_up_to: golem_common::model::OplogIndex::from_u64(
            params.sending_up_to,
        ),
        last_batch_start: golem_common::model::OplogIndex::from_u64(
            params.last_batch_start,
        ),
        delivery: params.delivery,
    } }
    SetRetryPolicy { override (oplog::OplogEntry::SetRetryPolicy(params)) => {
                    let named: golem_common::model::retry_policy::NamedRetryPolicy =
                        params.policy.try_into()?;
                    Ok(M::SetRetryPolicy {
                        timestamp: timestamp_from_datetime(params.timestamp),
                        entity_parent_start_index: None,
                        invocation_id: params.invocation_id.map(durable_invocation_id_from_wit),
                        policy: Box::new(named),
                    })
                } }
    RemoveRetryPolicy { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        entity_parent_start_index: None,
        invocation_id: params.invocation_id.map(durable_invocation_id_from_wit),
        name: params.name,
    } }
    CardEventQueued { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        entity_parent_start_index: None,
        event: Box::new(raw_queued_card_event_from_wit(params.event)?),
    } }
    CardInstalled { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        entity_parent_start_index: None,
        queued_event_index: params
        .queued_event_index
        .map(golem_common::model::OplogIndex::from_u64),
        card: serde_json::from_slice(&params.card).map_err(|err| err.to_string())?,
        wallet_generation: params.wallet_generation,
    } }
    CardInstallFailed { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        entity_parent_start_index: None,
        queued_event_index: golem_common::model::OplogIndex::from_u64(
            params.queued_event_index,
        ),
        card_id: card_id_from_wit(params.card_id),
        reason: card_install_failure_from_wit(params.reason),
    } }
    CardRevoked { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        entity_parent_start_index: None,
        queued_event_index: golem_common::model::OplogIndex::from_u64(
            params.queued_event_index,
        ),
        card_id: card_id_from_wit(params.card_id),
        wallet_generation: params.wallet_generation,
    } }
    CardExpired { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        entity_parent_start_index: None,
        card_id: card_id_from_wit(params.card_id),
        wallet_generation: params.wallet_generation,
    } }
    CardDerived { absent }
    CardTransferStarted { absent }
    CardTransferred { absent }
    CardRevokedCascade { absent }
    CardTransferConfirmed { absent }
    HostStreamFrame { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        parent_start_index: golem_common::base_model::OplogIndex::from_u64(
            params.parent_start_index,
        ),
        kind: params.kind.into(),
        payload: oplog_payload_from_wit(params.payload),
    } }
    ToolAttachmentRead { override (oplog::OplogEntry::ToolAttachmentRead(params)) => {
                    use golem_common::schema::FromSchema as _;
                    let observation = golem_schema::schema::wit::decode_typed(&params.observation).map_err(|error| error.to_string())?;
                    let observation = golem_common::base_model::oplog::attachment::ToolAttachmentReadObservation::from_value(observation.value()).map_err(|error| error.to_string())?;
                    observation.validate_payload_presence(params.payload.is_some())
                        .map_err(|error| format!("Invalid attachment read payload: {error:?}"))?;
                    Ok(M::ToolAttachmentRead {
                        timestamp: timestamp_from_datetime(params.timestamp),
                        entity_parent_start_index: params.entity_parent_start_index.map(golem_common::base_model::OplogIndex::from_u64),
                        observation: Box::new(observation),
                        payload: params.payload.map(oplog_payload_from_wit),
                    })
                } }
    ToolAttachmentControl { override (oplog::OplogEntry::ToolAttachmentControl(params)) => {
                    use golem_common::schema::FromSchema as _;
                    use golem_common::base_model::oplog::attachment::{ToolAttachmentId, ToolAttachmentControl};
                    let attachment = golem_schema::schema::wit::decode_typed(&params.attachment).map_err(|error| error.to_string())?;
                    let transition = golem_schema::schema::wit::decode_typed(&params.transition).map_err(|error| error.to_string())?;
                    Ok(M::ToolAttachmentControl {
                        timestamp: timestamp_from_datetime(params.timestamp),
                        entity_parent_start_index: params.entity_parent_start_index.map(golem_common::base_model::OplogIndex::from_u64),
                        attachment: ToolAttachmentId::from_value(attachment.value()).map_err(|error| error.to_string())?,
                        transition: ToolAttachmentControl::from_value(transition.value()).map_err(|error| error.to_string())?,
                    })
                } }
    StreamRegistered { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        entity_parent_start_index: None,
        record: oplog_payload_from_wit(params.record),
        summary: params.summary.map(durable_stream_summary_from_wit),
    } }
    StreamItems { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        entity_parent_start_index: None,
        record: oplog_payload_from_wit(params.record),
        summary: params.summary.map(durable_stream_summary_from_wit),
    } }
    StreamTerminal { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        entity_parent_start_index: None,
        record: oplog_payload_from_wit(params.record),
        summary: params.summary.map(durable_stream_summary_from_wit),
    } }
    StreamSession { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        entity_parent_start_index: None,
        record: oplog_payload_from_wit(params.record),
        summary: params.summary.map(durable_stream_summary_from_wit),
        tool_contract: params.tool_contract.map(golem_common::base_model::OplogIndex::from_u64),
    } }
    CompletionDiscarded { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        start_index: golem_common::base_model::OplogIndex::from_u64(params.start_index),
    } }
    CompletionDelivered { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        start_index: golem_common::base_model::OplogIndex::from_u64(params.start_index),
    } }
    FilesystemOrderingPoint { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        anchor: golem_common::base_model::OplogIndex::from_u64(params.anchor),
        point: params.point,
    } }
    InvocationCancelRequested { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        invocation_id: uuid::Uuid::from(params.invocation_id).into(),
        entity_parent_start_index: params.entity_parent_start_index.map(golem_common::base_model::OplogIndex::from_u64),
    } }
    AwaitedRpc { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        record: oplog_payload_from_wit(params.record),
    } }
    InvocationCancelDelivered { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        invocation_id: uuid::Uuid::from(params.invocation_id).into(),
        entity_parent_start_index: params.entity_parent_start_index.map(golem_common::base_model::OplogIndex::from_u64),
    } }
    SnapshotConfirmed { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        filesystem_snapshot: params.filesystem_snapshot.parse()?,
    } }
    SpanClosed { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        entity_parent_start_index: params.entity_parent_start_index.map(golem_common::base_model::OplogIndex::from_u64),
        resource_start_index: params.resource_start_index.map(golem_common::base_model::OplogIndex::from_u64),
        span_finished: raw_span_finished_from_wit(params.span_finished)?,
    } }
    SecretStandInCreated { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        mapping: serde_json::from_slice(&params.mapping).map_err(|error| error.to_string())?,
    } }
    RpcWaiterRegistered { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        invocation_id: uuid::Uuid::from(params.invocation_id).into(),
        waiter_agent_id: golem_component_host::agent::decode_agent_id(params.waiter_agent_id),
        waiter_environment_id: EnvironmentId::from(uuid::Uuid::from_u64_pair(
            params.waiter_environment_id.uuid.high_bits,
            params.waiter_environment_id.uuid.low_bits,
        )),
        waiter_fingerprint: golem_common::model::AgentFingerprint(uuid::Uuid::from(params.waiter_fingerprint)),
    } }
    RpcWaitersWoken { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        invocation_id: uuid::Uuid::from(params.invocation_id).into(),
    } }
    PeriodicSnapshotRejections { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        fingerprint: golem_common::model::AgentFingerprint(uuid::Uuid::from_u64_pair(
            params.fingerprint.high_bits,
            params.fingerprint.low_bits,
        )),
        indexes: params.indexes.into_iter().map(golem_common::base_model::OplogIndex::from_u64).collect(),
    } }
    SimulatedCrash { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        requester: Box::new(requester_from_wit(&params.requester)?),
    } }
    ResumeRequested { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        requester: Box::new(requester_from_wit(&params.requester)?),
    } }
    WebhookCreated { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        number: params.number,
        kind: params.kind.into(),
        options: Box::new(params.options.into()),
        creation_card: params
        .creation_card
        .map(|card| serde_json::from_slice(&card))
        .transpose()
        .map_err(|err| err.to_string())?,
    } }
    PromiseCreated { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        number: params.number,
        schema: oplog_payload_from_wit(params.schema),
        creating_invocation_id: uuid::Uuid::from(params.creating_invocation_id).into(),
        creation_card: params
        .creation_card
        .map(|card| serde_json::from_slice(&card))
        .transpose()
        .map_err(|err| err.to_string())?,
    } }
    WebhookClosed { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        number: params.number,
    } }
    PromiseCompleted { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        number: params.number,
        value: oplog_payload_from_wit(params.value),
    } }
    WebhookGate { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        number: params.number,
        open: params.open,
    } }
    ToolResultContract { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        digest: params.digest.try_into().map_err(|_| "Invalid tool result contract digest".to_string())?,
        contract: oplog_payload_from_wit(params.contract),
    } }
    UpdateDrainStarted { record (params) {
        timestamp: timestamp_from_datetime(params.timestamp),
        update_attempt_index: golem_common::base_model::OplogIndex::from_u64(params.update_attempt_index),
        deadline: timestamp_from_datetime(params.deadline),
    } }
});

golem_common::oplog_entry_metadata!(generate_entry_conversion;
raw (golem_common::model::oplog::OplogEntry => oplog::OplogEntry)
before (value) {}
{
    Create { override (M::Create {
                    timestamp,
                    parameters,
                }) => {
                    let golem_common::model::oplog::CreateParameters {
                        component_id: _,
                        agent_type_name,
                        canonical_key: _,
                        constructor_parameters: _,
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
                        create_request: _,
                        standalone_tool,
                        never_live,
                    } = *parameters;
                    Ok(Self::Create(oplog::RawCreateParameters {
                        timestamp: timestamp_to_instant(timestamp),
                        agent_id: golem_component_host::agent::encode_agent_id(agent_id),
                        agent_type_name: agent_type_name.map(|name| name.0),
                        owner_kind: match owner_kind {
                            golem_common::model::agent::OwnerKind::ComponentAgent => {
                                oplog::OwnerKind::ComponentAgent
                            }
                            golem_common::model::agent::OwnerKind::OplogProcessor => {
                                oplog::OwnerKind::OplogProcessor
                            }
                            golem_common::model::agent::OwnerKind::StandaloneTool => {
                                oplog::OwnerKind::StandaloneTool
                            }
                        },
                        agent_mode: match agent_mode {
                            golem_common::model::agent::AgentMode::Durable => oplog::AgentMode::Durable,
                            golem_common::model::agent::AgentMode::Ephemeral => {
                                oplog::AgentMode::Ephemeral
                            }
                        },
                        component_revision: component_revision.into(),
                        env,
                        environment_id: environment_id.into(),
                        created_by: golem_component_host::agent::encode_account_id(created_by),
                        parent: parent.map(golem_component_host::agent::encode_agent_id),
                        component_size,
                        initial_total_linear_memory_size,
                        initial_active_plugins: initial_active_plugins
                            .into_iter()
                            .map(|g| g.into())
                            .collect(),
                        local_agent_config: local_agent_config
                            .into_iter()
                            .map(|entry| {
                                encode_untyped_schema_value(entry.value).map(|value| {
                                    oplog::RawLocalAgentConfigEntry {
                                        path: entry.path,
                                        value,
                                    }
                                })
                            })
                            .collect::<Result<_, String>>()?,
                        instance_id: instance_id.into(),
                        never_live,
                        standalone_tool: standalone_tool.map(|tool| {
                            Ok::<_, String>(oplog::RawStandaloneToolInvocation {
                                tool_name: tool.tool_name.to_string(),
                                command_path: tool.command_path,
                                invocation_id: tool.invocation_id.0.into(),
                                caller: requester_to_wit(&tool.caller)?,
                            })
                        }).transpose()?,
                    }))
                } }
    Start { record () => RawStartParameters {
        timestamp: timestamp_to_instant(timestamp),
        parent_start_index: parent_start_index.map(|i| i.into()),
        function_name: function_name.to_string(),
        invocation_id: invocation_id.map(durable_invocation_id_to_wit),
        observational_owner: observational_owner.map(|i| i.into()),
        request: request.map(oplog_payload_to_wit).transpose()?,
        durable_function_type: durable_function_type.into(),
        span_started: span_started.map(|span| raw_span_started_to_wit(*span)),
        denial: denial,
        creation_record: creation_record.map(|record| golem_common::serialization::serialize(&*record)).transpose()?,
        tool_contract: tool_contract.map(|index| (*index).into()),
    } }
    End { record () => RawEndParameters {
        timestamp: timestamp_to_instant(timestamp),
        start_index: start_index.into(),
        response: response.map(oplog_payload_to_wit).transpose()?,
        forced_commit: forced_commit,
        span_finished: span_finished.map(raw_span_finished_to_wit),
        span_attributes: span_attributes.map(raw_span_attributes_to_wit),
        tool_contract: tool_contract.map(Into::into),
    } }
    Cancelled { record () => RawCancelledParameters {
        timestamp: timestamp_to_instant(timestamp),
        start_index: start_index.into(),
        partial: partial.map(oplog_payload_to_wit).transpose()?,
        span_finished: span_finished.map(raw_span_finished_to_wit),
        awaited_rpc_binding: awaited_rpc_binding.map(Into::into),
    } }
    AgentInvocationStarted { record () => RawAgentInvocationStartedParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        operation: (*operation).into(),
        payload: oplog_payload_to_wit(payload)?,
        trace_id: trace_id.to_string(),
        trace_states: trace_states,
        invocation_context: invocation_context.into_iter().map(|s| s.into()).collect(),
        wallet_pin: invocation_wallet_pin_to_wit(*wallet_pin),
        ancestors: invocation_ancestors_to_wit(&ancestors),
    } }
    AgentInvocationReturned { record () => RawAgentInvocationReturnedParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        result: oplog_payload_to_wit(result)?,
        method_name: method_name,
        component_revision: component_revision.get(),
    } }
    AgentInvocationFinished { record () => RawAgentInvocationFinishedParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        result: match result {
            golem_common::model::oplog::FinishedResult::Payload(payload) => oplog::FinishedResult::Payload(oplog_payload_to_wit(payload)?),
            golem_common::model::oplog::FinishedResult::Returned(index) => oplog::FinishedResult::Returned(index.into()),
        },
        method_name: method_name,
        consumed_fuel: consumed_fuel,
        component_revision: component_revision.get(),
        awaits_settlement: awaits_settlement,
        tool_contract: tool_contract.map(Into::into),
    } }
    AgentInvocationFailed { record (entity_parent_start_index) => RawAgentInvocationFailedParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        error: error.into(),
        start_index: start_index.into(),
        awaits_settlement: awaits_settlement,
    } }
    AgentInvocationSettled { record () => RawAgentInvocationSettledParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        consumed_fuel: consumed_fuel,
    } }
    Suspend { override (M::Suspend { timestamp }) => Ok(Self::Suspend(timestamp.into())) }
    Error { record (entity_parent_start_index) => RawErrorParameters {
        timestamp: timestamp_to_instant(timestamp),
        kind: kind.into(),
        invocation_id: invocation_id.map(|id| id.0.into()),
        error: error.into(),
        retry_from: retry_from.into(),
        retry_policy_state: retry_policy_state.map(|s| s.into()),
        retry_at: retry_at.map(timestamp_to_instant),
        retrying_start_index: retrying_start_index.map(Into::into),
    } }
    RecoverySucceeded { override (M::RecoverySucceeded { timestamp }) => Ok(Self::RecoverySucceeded(timestamp.into())) }
    Interrupted { override (M::Interrupted { timestamp }) => Ok(Self::Interrupted(timestamp.into())) }
    Exited { override (M::Exited { timestamp }) => Ok(Self::Exited(timestamp.into())) }
    PendingAgentInvocation { record () => RawPendingAgentInvocationParameters {
        timestamp: timestamp_to_instant(timestamp),
        not_before: not_before.map(timestamp_to_instant),
        invocation_id: invocation_id.0.into(),
        operation: (*operation).into(),
        payload: oplog_payload_to_wit(payload)?,
        trace_id: trace_id.to_string(),
        trace_states: trace_states,
        invocation_context: invocation_context.into_iter().map(|s| s.into()).collect(),
        ancestors: invocation_ancestors_to_wit(&ancestors),
        caller_waits: caller_waits,
        creation_record: creation_record.map(|record| record.0),
    } }
    PendingUpdate { record () => RawPendingUpdateParameters {
        timestamp: timestamp_to_instant(timestamp),
        description: description.try_into()?,
        update_attempt_index: update_attempt_index.map(Into::into),
        requester: requester_to_wit(&requester)?,
    } }
    SuccessfulUpdate { record (new_total_linear_memory_size) => RawSuccessfulUpdateParameters {
        timestamp: timestamp_to_instant(timestamp),
        target_revision: target_revision.into(),
        new_component_size: new_component_size,
        new_active_plugins: new_active_plugins.into_iter().map(|g| g.into()).collect(),
        snapshot_assisted_details: snapshot_assisted_details.map(|details| {
            oplog::SnapshotAssistedUpdateDetails {
                pending_update_index: details.pending_update_index.into(),
                source_component_revision: details.source_component_revision.into(),
                source_revision_start_index: details.source_revision_start_index.into(),
                snapshot_index: details.snapshot_index.into(),
            }
        }),
        bootstrap: bootstrap.map(oplog_region_to_wit),
    } }
    FailedUpdate { record (snapshot_fault) => FailedUpdateParameters {
        timestamp: timestamp_to_instant(timestamp),
        target_revision: target_revision.into(),
        details: details,
        update_attempt_index: update_attempt_index.map(Into::into),
        snapshot_assisted_details: snapshot_assisted_details.map(|details| {
            oplog::FailedSnapshotAssistedUpdateDetails {
                pending_update_index: details.pending_update_index.into(),
                source_component_revision: details.source_component_revision.into(),
                source_revision_start_index: details.source_revision_start_index.into(),
                snapshot_index: details.snapshot_index.into(),
            }
        }),
        failure_class: update_failure_class_to_wit(failure_class),
        divergence: divergence
            .map(|divergence| replay_divergence_to_wit(*divergence))
            .transpose()?,
    } }
    GrowMemory { record () => GrowMemoryParameters {
        timestamp: timestamp_to_instant(timestamp),
        delta: delta,
    } }
    MemorySizeReconciled { record () => MemorySizeReconciledParameters {
        timestamp: timestamp_to_instant(timestamp),
        bytes: bytes,
    } }
    CreateResource { record (entity_parent_start_index) => RawCreateResourceParameters {
        timestamp: timestamp_to_instant(timestamp),
        id: id.0,
        resource_type_id: oplog::ResourceTypeId {
            name: resource_type_id.name,
            owner: resource_type_id.owner,
        },
    } }
    DropResource { record (entity_parent_start_index) => RawDropResourceParameters {
        timestamp: timestamp_to_instant(timestamp),
        id: id.0,
        resource_type_id: oplog::ResourceTypeId {
            name: resource_type_id.name,
            owner: resource_type_id.owner,
        },
    } }
    Log { record () => RawLogParameters {
        timestamp: timestamp_to_instant(timestamp),
        parent_start_index: parent_start_index.map(|i| i.into()),
        invocation: invocation.map(|i| i.into()),
        level: level.into(),
        context: context,
        message: message,
        trace_context: trace_context.map(log_trace_context_to_wit),
    } }
    Restart { override (M::Restart { timestamp }) => Ok(Self::Restart(timestamp.into())) }
    Resumed { record () => RawResumedParameters {
        timestamp: timestamp_to_instant(timestamp),
        requester: optional_requester_to_wit(&requester)?,
    } }
    ActivatePlugin { record () => RawActivatePluginParameters {
        timestamp: timestamp_to_instant(timestamp),
        installation_id: installation_id.into(),
        requester: requester_to_wit(&requester)?,
    } }
    DeactivatePlugin { record () => RawDeactivatePluginParameters {
        timestamp: timestamp_to_instant(timestamp),
        installation_id: installation_id.into(),
        requester: requester_to_wit(&requester)?,
    } }
    Revert { record () => RawRevertParameters {
        timestamp: timestamp_to_instant(timestamp),
        dropped_region: oplog::OplogRegion {
            start: dropped_region.start.into(),
            end: dropped_region.end.into(),
        },
        restored_revision: restored_revision.get(),
        requester: requester_to_wit(&requester)?,
    } }
    CancelPendingInvocation { record () => RawCancelPendingInvocationParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        requester: optional_requester_to_wit(&requester)?,
        removal_reason: removal_reason.map(Into::into),
    } }
    BeginRemoteTransaction { record () => RawBeginRemoteTransactionParameters {
        timestamp: timestamp_to_instant(timestamp),
        transaction_id: transaction_id.to_string(),
        original_begin_index: original_begin_index.into(),
    } }
    PreCommitRemoteTransaction { record () => RemoteTransactionParameters {
        timestamp: timestamp_to_instant(timestamp),
        begin_index: begin_index.into(),
    } }
    PreRollbackRemoteTransaction { record () => RemoteTransactionParameters {
        timestamp: timestamp_to_instant(timestamp),
        begin_index: begin_index.into(),
    } }
    CommittedRemoteTransaction { record () => RemoteTransactionParameters {
        timestamp: timestamp_to_instant(timestamp),
        begin_index: begin_index.into(),
    } }
    RolledBackRemoteTransaction { record () => RemoteTransactionParameters {
        timestamp: timestamp_to_instant(timestamp),
        begin_index: begin_index.into(),
    } }
    Snapshot { record () => RawSnapshotParameters {
        timestamp: timestamp_to_instant(timestamp),
        data: oplog_payload_to_wit(data)?,
        mime_type: mime_type,
        active_cards: active_cards
        .into_iter()
        .map(|card| serde_json::to_vec(&card).map_err(|err| err.to_string()))
        .collect::<Result<Vec<_>, _>>()?,
        wallet_generation: wallet_generation,
        filesystem_snapshot: filesystem_snapshot.map(String::from),
        bootstrap: bootstrap.map(oplog_region_to_wit),
        parked_invocations: parked_invocations,
    } }
    OplogProcessorCheckpoint { record () => RawOplogProcessorCheckpointParameters {
        timestamp: timestamp_to_instant(timestamp),
        installation_id: installation_id.into(),
        source_component_revision: source_component_revision.into(),
        target_agent_id: golem_component_host::agent::encode_agent_id(target_agent_id),
        confirmed_up_to: confirmed_up_to.into(),
        sending_up_to: sending_up_to.into(),
        last_batch_start: last_batch_start.into(),
        delivery: delivery,
    } }
    SetRetryPolicy { record (entity_parent_start_index) => SetRetryPolicyParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.map(durable_invocation_id_to_wit),
        policy: (*policy).into(),
    } }
    RemoveRetryPolicy { record (entity_parent_start_index) => RemoveRetryPolicyParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.map(durable_invocation_id_to_wit),
        name: name,
    } }
    CardEventQueued { record (entity_parent_start_index) => CardEventQueuedParameters {
        timestamp: timestamp_to_instant(timestamp),
        event: raw_queued_card_event_to_wit(*event)?,
    } }
    CardInstalled { record (entity_parent_start_index) => RawCardInstalledParameters {
        timestamp: timestamp_to_instant(timestamp),
        queued_event_index: queued_event_index.map(Into::into),
        card: serde_json::to_vec(&card).map_err(|err| err.to_string())?,
        wallet_generation: wallet_generation,
    } }
    CardInstallFailed { record (entity_parent_start_index) => CardInstallFailedParameters {
        timestamp: timestamp_to_instant(timestamp),
        queued_event_index: queued_event_index.into(),
        card_id: card_id_to_wit(card_id),
        reason: card_install_failure_to_wit(reason),
    } }
    CardRevoked { record (entity_parent_start_index) => CardRevokedParameters {
        timestamp: timestamp_to_instant(timestamp),
        queued_event_index: queued_event_index.into(),
        card_id: card_id_to_wit(card_id),
        wallet_generation: wallet_generation,
    } }
    CardExpired { record (entity_parent_start_index) => CardExpiredParameters {
        timestamp: timestamp_to_instant(timestamp),
        card_id: card_id_to_wit(card_id),
        wallet_generation: wallet_generation,
    } }
    CardDerived { override (M::CardDerived { .. }) => Err(
                    "permission-card lifecycle entry is not representable in golem:api/oplog@1.5.0"
                        .to_string(),
                ) }
    CardTransferStarted { override (M::CardTransferStarted { .. }) => Err(
                    "permission-card lifecycle entry is not representable in golem:api/oplog@1.5.0"
                        .to_string(),
                ) }
    CardTransferred { override (M::CardTransferred { .. }) => Err(
                    "permission-card lifecycle entry is not representable in golem:api/oplog@1.5.0"
                        .to_string(),
                ) }
    CardRevokedCascade { override (M::CardRevokedCascade { .. }) => Err(
                    "permission-card lifecycle entry is not representable in golem:api/oplog@1.5.0"
                        .to_string(),
                ) }
    CardTransferConfirmed { override (M::CardTransferConfirmed { .. }) => Err(
                    "permission-card lifecycle entry is not representable in golem:api/oplog@1.5.0"
                        .to_string(),
                ) }
    HostStreamFrame { record () => RawHostStreamFrameParameters {
        timestamp: timestamp_to_instant(timestamp),
        parent_start_index: parent_start_index.into(),
        kind: kind.into(),
        payload: oplog_payload_to_wit(payload)?,
    } }
    ToolAttachmentRead { override (M::ToolAttachmentRead {
                    timestamp,
                    entity_parent_start_index,
                    observation,
                    payload,
                }) => {
                    use golem_common::schema::IntoTypedSchemaValue as _;
                    Ok(Self::ToolAttachmentRead(
                        oplog::RawToolAttachmentReadParameters {
                            timestamp: timestamp_to_instant(timestamp),
                            entity_parent_start_index: entity_parent_start_index.map(Into::into),
                            observation: encode_public_typed_schema_value(
                                (*observation)
                                    .into_typed_schema_value()
                                    .map_err(|error| error.to_string())?,
                            )?,
                            payload: payload.map(oplog_payload_to_wit).transpose()?,
                        },
                    ))
                } }
    ToolAttachmentControl { override (M::ToolAttachmentControl {
                    timestamp,
                    entity_parent_start_index,
                    attachment,
                    transition,
                }) => {
                    use golem_common::schema::IntoTypedSchemaValue as _;
                    Ok(Self::ToolAttachmentControl(
                        oplog::RawToolAttachmentControlParameters {
                            timestamp: timestamp_to_instant(timestamp),
                            entity_parent_start_index: entity_parent_start_index.map(Into::into),
                            attachment: encode_public_typed_schema_value(
                                attachment
                                    .into_typed_schema_value()
                                    .map_err(|error| error.to_string())?,
                            )?,
                            transition: encode_public_typed_schema_value(
                                transition
                                    .into_typed_schema_value()
                                    .map_err(|error| error.to_string())?,
                            )?,
                        },
                    ))
                } }
    StreamRegistered { record (entity_parent_start_index) => RawDurableStreamRecordParameters {
        timestamp: timestamp_to_instant(timestamp),
        record: oplog_payload_to_wit(record)?,
        summary: summary.map(durable_stream_summary_to_wit),
    } }
    StreamItems { record (entity_parent_start_index) => RawDurableStreamRecordParameters {
        timestamp: timestamp_to_instant(timestamp),
        record: oplog_payload_to_wit(record)?,
        summary: summary.map(durable_stream_summary_to_wit),
    } }
    StreamTerminal { record (entity_parent_start_index) => RawDurableStreamRecordParameters {
        timestamp: timestamp_to_instant(timestamp),
        record: oplog_payload_to_wit(record)?,
        summary: summary.map(durable_stream_summary_to_wit),
    } }
    StreamSession { record (entity_parent_start_index) => RawStreamSessionParameters {
        timestamp: timestamp_to_instant(timestamp),
        record: oplog_payload_to_wit(record)?,
        summary: summary.map(durable_stream_summary_to_wit),
        tool_contract: tool_contract.map(Into::into),
    } }
    CompletionDiscarded { record () => RawCompletionDiscardedParameters {
        timestamp: timestamp_to_instant(timestamp),
        start_index: start_index.into(),
    } }
    CompletionDelivered { record () => RawCompletionDeliveredParameters {
        timestamp: timestamp_to_instant(timestamp),
        start_index: start_index.into(),
    } }
    FilesystemOrderingPoint { record () => RawFilesystemOrderingPointParameters {
        timestamp: timestamp_to_instant(timestamp),
        anchor: anchor.into(),
        point: point,
    } }
    InvocationCancelRequested { record () => InvocationCancelRequestedParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        entity_parent_start_index: entity_parent_start_index.map(Into::into),
    } }
    AwaitedRpc { record () => RawAwaitedRpcParameters {
        timestamp: timestamp_to_instant(timestamp),
        record: oplog_payload_to_wit(record)?,
    } }
    InvocationCancelDelivered { record () => RawInvocationCancelDeliveredParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        entity_parent_start_index: entity_parent_start_index.map(Into::into),
    } }
    SnapshotConfirmed { record () => SnapshotConfirmedParameters {
        timestamp: timestamp_to_instant(timestamp),
        filesystem_snapshot: filesystem_snapshot.into(),
    } }
    SpanClosed { record () => RawSpanClosedParameters {
        timestamp: timestamp_to_instant(timestamp),
        entity_parent_start_index: entity_parent_start_index.map(Into::into),
        resource_start_index: resource_start_index.map(Into::into),
        span_finished: raw_span_finished_to_wit(span_finished),
    } }
    SecretStandInCreated { record () => RawSecretStandInCreatedParameters {
        timestamp: timestamp_to_instant(timestamp),
        mapping: serde_json::to_vec(&mapping).map_err(|error| error.to_string())?,
    } }
    RpcWaiterRegistered { record () => RpcWaiterRegisteredParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        waiter_agent_id: golem_component_host::agent::encode_agent_id(waiter_agent_id),
        waiter_environment_id: waiter_environment_id.into(),
        waiter_fingerprint: waiter_fingerprint.0.into(),
    } }
    RpcWaitersWoken { record () => RpcWaitersWokenParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
    } }
    PeriodicSnapshotRejections { record () => RawPeriodicSnapshotRejectionsParameters {
        timestamp: timestamp_to_instant(timestamp),
        fingerprint: fingerprint.0.into(),
        indexes: indexes.into_iter().map(Into::into).collect(),
    } }
    SimulatedCrash { record () => RawSimulatedCrashParameters {
        timestamp: timestamp_to_instant(timestamp),
        requester: requester_to_wit(&requester)?,
    } }
    ResumeRequested { record () => RawResumeRequestedParameters {
        timestamp: timestamp_to_instant(timestamp),
        requester: requester_to_wit(&requester)?,
    } }
    WebhookCreated { record () => RawWebhookCreatedParameters {
        timestamp: timestamp_to_instant(timestamp),
        number: number,
        kind: kind.into(),
        options: (*options).into(),
        creation_card: creation_card
        .map(|card| serde_json::to_vec(&card))
        .transpose()
        .map_err(|err| err.to_string())?,
    } }
    PromiseCreated { record () => RawPromiseCreatedParameters {
        timestamp: timestamp_to_instant(timestamp),
        number: number,
        schema: oplog_payload_to_wit(schema)?,
        creating_invocation_id: creating_invocation_id.0.into(),
        creation_card: creation_card
        .map(|card| serde_json::to_vec(&card))
        .transpose()
        .map_err(|err| err.to_string())?,
    } }
    WebhookClosed { record () => WebhookClosedParameters {
        timestamp: timestamp_to_instant(timestamp),
        number: number,
    } }
    PromiseCompleted { record () => RawPromiseCompletedParameters {
        timestamp: timestamp_to_instant(timestamp),
        number: number,
        value: oplog_payload_to_wit(value)?,
    } }
    WebhookGate { record () => WebhookGateParameters {
        timestamp: timestamp_to_instant(timestamp),
        number: number,
        open: open,
    } }
    ToolResultContract { record () => RawToolResultContractParameters {
        timestamp: timestamp_to_instant(timestamp),
        digest: digest.to_vec(),
        contract: oplog_payload_to_wit(contract)?,
    } }
    UpdateDrainStarted { record () => UpdateDrainStartedParameters {
        timestamp: timestamp_to_instant(timestamp),
        update_attempt_index: update_attempt_index.into(),
        deadline: timestamp_to_instant(deadline),
    } }
});
