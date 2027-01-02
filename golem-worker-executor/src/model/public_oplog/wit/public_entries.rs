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
use golem_common::model::oplog::PublicParentInvocation;
use golem_common::model::oplog::public_oplog_entry::AgentInvocationReturnedParams;
use golem_common::model::oplog::public_oplog_entry::AwaitedRpcParams;

fn encode_tool_error(error: SerializableToolError) -> Result<wire::ToolError, String> {
    Ok(match error {
        SerializableToolError::InvalidToolName(error) => wire::ToolError::InvalidToolName(error),
        SerializableToolError::InvalidCommandPath(path) => {
            wire::ToolError::InvalidCommandPath(path)
        }
        SerializableToolError::InvalidInput(error) => wire::ToolError::InvalidInput(error),
        SerializableToolError::ConstraintViolation(error) => {
            wire::ToolError::ConstraintViolation(error)
        }
        SerializableToolError::InvalidResult(error) => wire::ToolError::InvalidResult(error),
        SerializableToolError::CustomError(error) => {
            wire::ToolError::CustomError(wire::CustomToolError {
                name: error.name,
                payload: encode_public_typed_schema_value(error.payload)?,
            })
        }
    })
}

fn encode_tool_rpc_error(error: SerializableToolRpcError) -> Result<wire::RpcError, String> {
    Ok(match error {
        SerializableToolRpcError::ProtocolError(error) => wire::RpcError::ProtocolError(error),
        SerializableToolRpcError::Denied(error) => wire::RpcError::Denied(error),
        SerializableToolRpcError::NotFound(error) => wire::RpcError::NotFound(error),
        SerializableToolRpcError::RemoteInternalError(error) => {
            wire::RpcError::RemoteInternalError(error)
        }
        SerializableToolRpcError::RemoteToolError(error) => {
            wire::RpcError::RemoteToolError(encode_tool_error(*error)?)
        }
        SerializableToolRpcError::Cancelled => {
            wire::RpcError::Cancelled("tool invocation was cancelled".to_string())
        }
        SerializableToolRpcError::ResourceExhausted(error) => {
            wire::RpcError::ResourceExhausted(error)
        }
    })
}

golem_common::oplog_entry_metadata!(generate_entry_conversion;
public (PublicOplogEntry => oplog::PublicOplogEntry)
before (value) { let mut value = value; value.redact_host_managed_values_for_external(); }
{
    Create { record CreateParams => CreateParameters {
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
            golem_common::model::agent::AgentMode::Ephemeral => oplog::AgentMode::Ephemeral,
        },
        component_revision: component_revision.into(),
        env: env.into_iter().collect(),
        created_by: golem_component_host::agent::encode_account_id(created_by),
        environment_id: environment_id.into(),
        parent: parent.map(golem_component_host::agent::encode_agent_id),
        component_size: component_size,
        initial_total_linear_memory_size: initial_total_linear_memory_size,
        initial_active_plugins: initial_active_plugins
        .into_iter()
        .map(|pr| pr.into())
        .collect(),
        local_agent_config: local_agent_config
        .into_iter()
        .map(|lac| {
            Ok(oplog::LocalAgentConfigEntry {
                path: lac.path,
                value: encode_public_typed_schema_value(lac.value)?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?,
        instance_id: instance_id.into(),
        never_live: never_live,
        standalone_tool: standalone_tool.map(|tool| oplog::StandaloneToolInvocation {
            tool_name: tool.tool_name.to_string(),
            command_path: tool.command_path,
            invocation_id: tool.invocation_id.0.into(),
            caller: public_caller_to_wit(tool.caller),
        }),
    } }
    Start { record StartParams => StartParameters {
        timestamp: timestamp_to_instant(timestamp),
        parent_start_index: parent_start_index.map(|c| c.into()),
        function_name: function_name,
        invocation_id: invocation_id.map(durable_invocation_id_to_wit),
        observational_owner: observational_owner.map(|i| i.into()),
        request: request.map(encode_public_typed_schema_value).transpose()?,
        durable_function_type: durable_function_type.into(),
        span_started: span_started.map(public_span_started_to_wit),
        denial: denial,
    } }
    End { record EndParams => EndParameters {
        timestamp: timestamp_to_instant(timestamp),
        start_index: start_index.into(),
        response: response.map(encode_public_typed_schema_value).transpose()?,
        forced_commit: forced_commit,
        span_finished: span_finished.map(public_span_finished_to_wit),
        span_attributes: span_attributes.map(public_span_attributes_to_wit),
    } }
    Cancelled { record CancelledParams => CancelledParameters {
        timestamp: timestamp_to_instant(timestamp),
        start_index: start_index.into(),
        partial: partial.map(encode_public_typed_schema_value).transpose()?,
        span_finished: span_finished.map(public_span_finished_to_wit),
    } }
    AgentInvocationStarted { record AgentInvocationStartedParams => AgentInvocationStartedParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        invocation: invocation.try_into()?,
        wallet_pin: public_invocation_wallet_pin_to_wit(wallet_pin),
        ancestors: public_agent_ancestors_to_wit(ancestors),
    } }
    AgentInvocationReturned { record AgentInvocationReturnedParams => AgentInvocationReturnedParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        result: encode_public_typed_schema_value(result)?,
        method_name: method_name,
        component_revision: component_revision.get(),
    } }
    AgentInvocationFinished { record AgentInvocationFinishedParams => AgentInvocationFinishedParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        result: result.try_into()?,
        method_name: method_name,
        consumed_fuel: consumed_fuel,
        component_revision: component_revision.get(),
        awaits_settlement: awaits_settlement,
    } }
    AgentInvocationFailed { record AgentInvocationFailedParams => AgentInvocationFailedParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        error: error,
        start_index: start_index.into(),
        awaits_settlement: awaits_settlement,
    } }
    AgentInvocationSettled { record AgentInvocationSettledParams => AgentInvocationSettledParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        consumed_fuel: consumed_fuel,
    } }
    Suspend { override (PublicOplogEntry::Suspend(SuspendParams { timestamp })) => Ok({
                    Self::Suspend(timestamp.into())
                }) }
    Error { record ErrorParams => ErrorParameters {
        timestamp: timestamp_to_instant(timestamp),
        kind: kind.into(),
        invocation_id: invocation_id.map(|id| id.0.into()),
        error: error.to_string(),
        retry_from: retry_from.into(),
        retry_policy_state: retry_policy_state.map(|s| {
            let internal: golem_common::model::RetryPolicyState = s.into();
            internal.into()
        }),
        retry_at: retry_at.map(timestamp_to_instant),
        retrying_start_index: retrying_start_index.map(Into::into),
    } }
    RecoverySucceeded { override (PublicOplogEntry::RecoverySucceeded(RecoverySucceededParams { timestamp })) => Ok({
                    Self::RecoverySucceeded(timestamp.into())
                }) }
    Interrupted { override (PublicOplogEntry::Interrupted(InterruptedParams { timestamp })) => Ok({
                    Self::Interrupted(timestamp.into())
                }) }
    Exited { override (PublicOplogEntry::Exited(ExitedParams { timestamp })) => Ok(Self::Exited(timestamp.into())) }
    PendingAgentInvocation { record PendingAgentInvocationParams => PendingAgentInvocationParameters {
        timestamp: timestamp_to_instant(timestamp),
        not_before: not_before.map(timestamp_to_instant),
        invocation: invocation.try_into()?,
        ancestors: public_agent_ancestors_to_wit(ancestors),
    } }
    PendingUpdate { record PendingUpdateParams => PendingUpdateParameters {
        timestamp: timestamp_to_instant(timestamp),
        target_revision: target_revision.into(),
        description: description.into(),
        update_attempt_index: update_attempt_index.into(),
        requester: public_caller_to_wit(requester),
    } }
    SuccessfulUpdate { record SuccessfulUpdateParams => SuccessfulUpdateParameters {
        timestamp: timestamp_to_instant(timestamp),
        target_revision: target_revision.into(),
        new_component_size: new_component_size,
        new_active_plugins: new_active_plugins.into_iter().map(|pr| pr.into()).collect(),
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
    FailedUpdate { record FailedUpdateParams => FailedUpdateParameters {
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
    GrowMemory { record GrowMemoryParams => GrowMemoryParameters {
        timestamp: timestamp_to_instant(timestamp),
        delta: delta,
    } }
    MemorySizeReconciled { record MemorySizeReconciledParams => MemorySizeReconciledParameters {
        timestamp: timestamp_to_instant(timestamp),
        bytes: bytes,
    } }
    CreateResource { record CreateResourceParams => CreateResourceParameters {
        timestamp: timestamp_to_instant(timestamp),
        id: id.0,
        name: name,
        owner: owner,
    } }
    DropResource { record DropResourceParams => DropResourceParameters {
        timestamp: timestamp_to_instant(timestamp),
        id: id.0,
        name: name,
        owner: owner,
    } }
    Log { record LogParams => LogParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.map(|id| id.0.into()),
        level: level.into(),
        context: context,
        message: message,
        trace_context: trace_context.map(log_trace_context_to_wit),
    } }
    Restart { override (PublicOplogEntry::Restart(RestartParams { timestamp })) => Ok({
                    Self::Restart(timestamp.into())
                }) }
    Resumed { record ResumedParams => ResumedParameters {
        timestamp: timestamp_to_instant(timestamp),
        requester: requester.map(public_caller_to_wit),
    } }
    ActivatePlugin { record ActivatePluginParams => ActivatePluginParameters {
        timestamp: timestamp_to_instant(timestamp),
        plugin: plugin.into(),
        requester: public_caller_to_wit(requester),
    } }
    DeactivatePlugin { record DeactivatePluginParams => DeactivatePluginParameters {
        timestamp: timestamp_to_instant(timestamp),
        plugin: plugin.into(),
        requester: public_caller_to_wit(requester),
    } }
    Revert { record RevertParams => RevertParameters {
        timestamp: timestamp_to_instant(timestamp),
        dropped_region: oplog::OplogRegion {
            start: dropped_region.start.into(),
            end: dropped_region.end.into(),
        },
        restored_revision: restored_revision.get(),
        requester: public_caller_to_wit(requester),
    } }
    CancelPendingInvocation { record CancelPendingInvocationParams => CancelPendingInvocationParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        requester: requester.map(public_caller_to_wit),
        removal_reason: removal_reason.map(Into::into),
    } }
    BeginRemoteTransaction { record BeginRemoteTransactionParams => BeginRemoteTransactionParameters {
        timestamp: timestamp_to_instant(timestamp),
        transaction_id: transaction_id.into(),
    } }
    PreCommitRemoteTransaction { record PreCommitRemoteTransactionParams => RemoteTransactionParameters {
        timestamp: timestamp_to_instant(timestamp),
        begin_index: begin_index.into(),
    } }
    PreRollbackRemoteTransaction { record PreRollbackRemoteTransactionParams => RemoteTransactionParameters {
        timestamp: timestamp_to_instant(timestamp),
        begin_index: begin_index.into(),
    } }
    CommittedRemoteTransaction { record CommittedRemoteTransactionParams => RemoteTransactionParameters {
        timestamp: timestamp_to_instant(timestamp),
        begin_index: begin_index.into(),
    } }
    RolledBackRemoteTransaction { record RolledBackRemoteTransactionParams => RemoteTransactionParameters {
        timestamp: timestamp_to_instant(timestamp),
        begin_index: begin_index.into(),
    } }
    Snapshot { override (PublicOplogEntry::Snapshot(SnapshotParams {
                    timestamp,
                    data,
                    filesystem_snapshot,
                    bootstrap,
                })) => Ok({
                    let (snapshot_bytes, mime_type) = match data {
                        PublicSnapshotData::Raw(RawSnapshotData { data, mime_type }) => {
                            (data, mime_type)
                        }
                        PublicSnapshotData::Json(JsonSnapshotData { data }) => (
                            serde_json::to_vec(&data).unwrap_or_default(),
                            "application/json".to_string(),
                        ),
                        PublicSnapshotData::Multipart(multipart) => multipart_to_raw(multipart),
                    };
                    Self::Snapshot(oplog::SnapshotParameters {
                        timestamp: timestamp_to_instant(timestamp),
                        data: oplog::SnapshotData {
                            data: snapshot_bytes,
                            mime_type,
                        },
                        filesystem_snapshot,
                        bootstrap: bootstrap.map(oplog_region_to_wit),
                    })
                }) }
    OplogProcessorCheckpoint { record OplogProcessorCheckpointParams => OplogProcessorCheckpointParameters {
        timestamp: timestamp_to_instant(timestamp),
        plugin: plugin.into(),
        source_component_revision: source_component_revision.into(),
        target_agent_id: golem_component_host::agent::encode_agent_id(target_agent_id),
        confirmed_up_to: confirmed_up_to.into(),
        sending_up_to: sending_up_to.into(),
        last_batch_start: last_batch_start.into(),
    } }
    SetRetryPolicy { override (PublicOplogEntry::SetRetryPolicy(SetRetryPolicyParams { timestamp, invocation_id, policy })) => Ok({
                    let named: golem_common::model::retry_policy::NamedRetryPolicy = policy.into();
                    let wit_named: golem_component_host::bindings::golem::api::retry::NamedRetryPolicy = named.into();
                    Self::SetRetryPolicy(oplog::SetRetryPolicyParameters {
                        timestamp: timestamp_to_instant(timestamp),
                        invocation_id: invocation_id.map(durable_invocation_id_to_wit),
                        policy: wit_named,
                    })
                }) }
    RemoveRetryPolicy { record RemoveRetryPolicyParams => RemoveRetryPolicyParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.map(durable_invocation_id_to_wit),
        name: name,
    } }
    CardEventQueued { record CardEventQueuedParams => CardEventQueuedParameters {
        timestamp: timestamp_to_instant(timestamp),
        event: queued_card_event_to_wit(event)?,
    } }
    CardInstalled { record CardInstalledParams => CardInstalledParameters {
        timestamp: timestamp_to_instant(timestamp),
        queued_event_index: queued_event_index.map(Into::into),
        card_id: card_id_to_wit(card_id),
        wallet_generation: wallet_generation,
    } }
    CardInstallFailed { record CardInstallFailedParams => CardInstallFailedParameters {
        timestamp: timestamp_to_instant(timestamp),
        queued_event_index: queued_event_index.into(),
        card_id: card_id_to_wit(card_id),
        reason: card_install_failure_to_wit(reason),
    } }
    CardRevoked { record CardRevokedParams => CardRevokedParameters {
        timestamp: timestamp_to_instant(timestamp),
        queued_event_index: queued_event_index.into(),
        card_id: card_id_to_wit(card_id),
        wallet_generation: wallet_generation,
    } }
    CardExpired { record CardExpiredParams => CardExpiredParameters {
        timestamp: timestamp_to_instant(timestamp),
        card_id: card_id_to_wit(card_id),
        wallet_generation: wallet_generation,
    } }
    CardDerived { override (PublicOplogEntry::CardDerived(_)) => Err(
                        "permission-card lifecycle entry is not representable in golem:api/oplog@1.5.0"
                            .to_string(),
                    ) }
    CardTransferStarted { override (PublicOplogEntry::CardTransferStarted(_)) => Err(
                        "permission-card lifecycle entry is not representable in golem:api/oplog@1.5.0"
                            .to_string(),
                    ) }
    CardTransferred { override (PublicOplogEntry::CardTransferred(_)) => Err(
                        "permission-card lifecycle entry is not representable in golem:api/oplog@1.5.0"
                            .to_string(),
                    ) }
    CardRevokedCascade { override (PublicOplogEntry::CardRevokedCascade(_)) => Err(
                        "permission-card lifecycle entry is not representable in golem:api/oplog@1.5.0"
                            .to_string(),
                    ) }
    CardTransferConfirmed { override (PublicOplogEntry::CardTransferConfirmed(_)) => Err(
                        "permission-card lifecycle entry is not representable in golem:api/oplog@1.5.0"
                            .to_string(),
                    ) }
    HostStreamFrame { record HostStreamFrameParams => HostStreamFrameParameters {
        timestamp: timestamp_to_instant(timestamp),
        parent_start_index: parent_start_index.into(),
        kind: kind.into(),
        payload: encode_public_typed_schema_value(payload)?,
    } }
    ToolAttachmentRead { record ToolAttachmentReadParams => ToolAttachmentReadParameters {
        timestamp: timestamp_to_instant(timestamp),
        observation: encode_public_typed_schema_value(observation)?,
        payload: payload,
    } }
    ToolAttachmentControl { record ToolAttachmentControlParams => ToolAttachmentControlParameters {
        timestamp: timestamp_to_instant(timestamp),
        attachment: encode_public_typed_schema_value(attachment)?,
        transition: encode_public_typed_schema_value(transition)?,
    } }
    StreamRegistered { record StreamRegisteredParams => DurableStreamRecordParameters {
        timestamp: timestamp_to_instant(timestamp),
        record: encode_public_typed_schema_value(record)?,
    } }
    StreamItems { record StreamItemsParams => DurableStreamRecordParameters {
        timestamp: timestamp_to_instant(timestamp),
        record: encode_public_typed_schema_value(record)?,
    } }
    StreamTerminal { record StreamTerminalParams => DurableStreamRecordParameters {
        timestamp: timestamp_to_instant(timestamp),
        record: encode_public_typed_schema_value(record)?,
    } }
    StreamSession { record StreamSessionParams => DurableStreamRecordParameters {
        timestamp: timestamp_to_instant(timestamp),
        record: encode_public_typed_schema_value(record)?,
    } }
    CompletionDiscarded { record CompletionDiscardedParams => CompletionDiscardedParameters {
        timestamp: timestamp_to_instant(timestamp),
        start_index: start_index.into(),
    } }
    CompletionDelivered { record CompletionDeliveredParams => CompletionDeliveredParameters {
        timestamp: timestamp_to_instant(timestamp),
        start_index: start_index.into(),
    } }
    FilesystemOrderingPoint { record FilesystemOrderingPointParams => FilesystemOrderingPointParameters {
        timestamp: timestamp_to_instant(timestamp),
        anchor: anchor.into(),
        point: point,
    } }
    InvocationCancelRequested { record InvocationCancelRequestedParams => InvocationCancelRequestedParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        entity_parent_start_index: entity_parent_start_index.map(Into::into),
    } }
    AwaitedRpc { record AwaitedRpcParams => AwaitedRpcParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        record_kind: record_kind,
    } }
    InvocationCancelDelivered { record InvocationCancelDeliveredParams => InvocationCancelDeliveredParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
    } }
    SnapshotConfirmed { record SnapshotConfirmedParams => SnapshotConfirmedParameters {
        timestamp: timestamp_to_instant(timestamp),
        filesystem_snapshot: filesystem_snapshot,
    } }
    SpanClosed { record SpanClosedParams => SpanClosedParameters {
        timestamp: timestamp_to_instant(timestamp),
        resource_start_index: resource_start_index.map(Into::into),
        span_finished: public_span_finished_to_wit(span_finished),
    } }
    SecretStandInCreated { record SecretStandInCreatedParams => SecretStandInCreatedParameters {
        timestamp: timestamp_to_instant(timestamp),
        secret: secret,
    } }
    RpcWaiterRegistered { record RpcWaiterRegisteredParams => RpcWaiterRegisteredParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
        waiter_agent_id: golem_component_host::agent::encode_agent_id(waiter_agent_id),
        waiter_environment_id: waiter_environment_id.into(),
        waiter_fingerprint: waiter_fingerprint.0.into(),
    } }
    RpcWaitersWoken { record RpcWaitersWokenParams => RpcWaitersWokenParameters {
        timestamp: timestamp_to_instant(timestamp),
        invocation_id: invocation_id.0.into(),
    } }
    PeriodicSnapshotRejections { record PeriodicSnapshotRejectionsParams => PeriodicSnapshotRejectionsParameters {
        timestamp: timestamp_to_instant(timestamp),
        indexes: indexes.into_iter().map(Into::into).collect(),
    } }
    SimulatedCrash { record SimulatedCrashParams => SimulatedCrashParameters {
        timestamp: timestamp_to_instant(timestamp),
        requester: public_caller_to_wit(requester),
    } }
    ResumeRequested { record ResumeRequestedParams => ResumeRequestedParameters {
        timestamp: timestamp_to_instant(timestamp),
        requester: public_caller_to_wit(requester),
    } }
    WebhookCreated { record WebhookCreatedParams => WebhookCreatedParameters {
        timestamp: timestamp_to_instant(timestamp),
        number: number,
        kind: kind.into(),
        options: options.into(),
        creation_card_id: creation_card_id.map(card_id_to_wit),
    } }
    PromiseCreated { record PromiseCreatedParams => PromiseCreatedParameters {
        timestamp: timestamp_to_instant(timestamp),
        number: number,
        schema: encode_graph(&schema).map_err(|error| error.to_string())?,
        creating_invocation_id: creating_invocation_id.0.into(),
        creation_card_id: creation_card_id.map(card_id_to_wit),
    } }
    WebhookClosed { record WebhookClosedParams => WebhookClosedParameters {
        timestamp: timestamp_to_instant(timestamp),
        number: number,
    } }
    PromiseCompleted { record PromiseCompletedParams => PromiseCompletedParameters {
        timestamp: timestamp_to_instant(timestamp),
        number: number,
        value: encode_public_typed_schema_value(value)?,
    } }
    WebhookGate { record WebhookGateParams => WebhookGateParameters {
        timestamp: timestamp_to_instant(timestamp),
        number: number,
        open: open,
    } }
    ToolResultContract { record ToolResultContractParams => ToolResultContractParameters {
        timestamp: timestamp_to_instant(timestamp),
        result: result.map(|schema| encode_graph(&schema)).transpose().map_err(|error| error.to_string())?,
    } }
});

/// The WIT form of the invocation whose code made a call.
fn public_parent_invocation_to_wit(parent: PublicParentInvocation) -> oplog::ParentInvocation {
    match parent {
        PublicParentInvocation::Invocation(id) => {
            oplog::ParentInvocation::Invocation(id.invocation_id)
        }
        PublicParentInvocation::AgentWork(work) => oplog::ParentInvocation::AgentWork(
            golem_component_host::agent::encode_agent_id(work.agent_id),
        ),
    }
}

/// The WIT form of a public caller. The WIT user record has no claims, so a guest never gets them,
/// whatever the public caller holds.
pub(super) fn public_caller_to_wit(caller: PublicCaller) -> oplog::PublicCaller {
    oplog::PublicCaller {
        original: public_principal_to_wit(caller.original),
        immediate: public_principal_to_wit(caller.immediate),
        tokens: caller
            .tokens
            .into_iter()
            .map(|token| oplog::PublicTokenProvenance {
                id: token.id.into(),
                maker: token.maker.map(public_pair_to_wit),
            })
            .collect(),
    }
}

fn public_pair_to_wit(pair: Pair) -> oplog::PublicPrincipalRef {
    oplog::PublicPrincipalRef {
        issuer: pair.issuer,
        subject: pair.subject,
    }
}

fn public_principal_to_wit(principal: PublicPrincipal) -> oplog::PublicPrincipal {
    match principal {
        PublicPrincipal::User(user) => oplog::PublicPrincipal::User(oplog::PublicUserPrincipal {
            pair: public_pair_to_wit(user.pair),
            authenticated_at: timestamp_to_instant(user.authenticated_at),
        }),
        PublicPrincipal::Account(account) => {
            oplog::PublicPrincipal::Account(oplog::PublicAccountPrincipal {
                pair: public_pair_to_wit(account.pair),
                account_id: golem_component_host::agent::encode_account_id(account.account_id),
                authentication: match account.authentication {
                    AccountAuthentication::ApiToken => oplog::PublicAccountAuthentication::ApiToken,
                    AccountAuthentication::BootstrapToken => {
                        oplog::PublicAccountAuthentication::BootstrapToken
                    }
                    AccountAuthentication::SignIn => oplog::PublicAccountAuthentication::SignIn,
                },
            })
        }
        PublicPrincipal::Agent(agent) => {
            oplog::PublicPrincipal::Agent(oplog::PublicAgentPrincipal {
                pair: public_pair_to_wit(agent.pair),
                agent_id: golem_component_host::agent::encode_agent_id(agent.agent_id),
                agent_type: agent.agent_type,
                environment_id: agent.environment_id.into(),
            })
        }
        PublicPrincipal::Tool(tool) => oplog::PublicPrincipal::Tool(oplog::PublicToolPrincipal {
            pair: public_pair_to_wit(tool.pair),
            environment_id: tool.environment_id.into(),
            tool_name: tool.tool_name,
        }),
        PublicPrincipal::Anonymous(_) => oplog::PublicPrincipal::Anonymous,
    }
}

impl TryFrom<PublicAgentInvocation> for oplog::AgentInvocation {
    type Error = String;

    fn try_from(value: PublicAgentInvocation) -> Result<Self, Self::Error> {
        Ok(match value {
            PublicAgentInvocation::AgentInitialization(params) => {
                Self::AgentInitialization(oplog::AgentInitializationParameters {
                    invocation_id: params.invocation_id.0.into(),
                    constructor_parameters: encode_public_typed_schema_value(
                        params.constructor_parameters,
                    )?,
                    trace_id: params.trace_id.to_string(),
                    trace_states: params.trace_states,
                    invocation_context: params
                        .invocation_context
                        .into_iter()
                        .map(|inner| inner.into_iter().map(|span| span.into()).collect())
                        .collect(),
                    caller: public_caller_to_wit(params.caller),
                    parent_invocation: params
                        .parent_invocation
                        .map(public_parent_invocation_to_wit),
                })
            }
            PublicAgentInvocation::AgentMethodInvocation(params) => {
                Self::AgentMethodInvocation(oplog::AgentMethodInvocationParameters {
                    invocation_id: params.invocation_id.0.into(),
                    method_name: params.method_name,
                    function_input: encode_public_typed_schema_value(params.function_input)?,
                    trace_id: params.trace_id.to_string(),
                    trace_states: params.trace_states,
                    invocation_context: params
                        .invocation_context
                        .into_iter()
                        .map(|inner| inner.into_iter().map(|span| span.into()).collect())
                        .collect(),
                    caller: public_caller_to_wit(params.caller),
                    parent_invocation: params
                        .parent_invocation
                        .map(public_parent_invocation_to_wit),
                })
            }
            PublicAgentInvocation::ExternalTool(params) => {
                Self::ExternalTool(oplog::ExternalToolInvocationParameters {
                    invocation_id: params.invocation_id.0.into(),
                    tool_name: params.tool_name,
                    command_path: params.command_path,
                    input: encode_public_typed_schema_value(params.input)?,
                    trace_id: params.trace_id.to_string(),
                    trace_states: params.trace_states,
                    invocation_context: params
                        .invocation_context
                        .into_iter()
                        .map(|inner| inner.into_iter().map(|span| span.into()).collect())
                        .collect(),
                    caller: public_caller_to_wit(params.caller),
                    parent_invocation: params
                        .parent_invocation
                        .map(public_parent_invocation_to_wit),
                })
            }
            PublicAgentInvocation::SaveSnapshot(params) => {
                Self::SaveSnapshot(oplog::SaveSnapshotParameters {
                    caller: public_caller_to_wit(params.caller),
                })
            }
            PublicAgentInvocation::LoadSnapshot(params) => {
                let (data, mime_type) = match params.snapshot {
                    PublicSnapshotData::Raw(RawSnapshotData { data, mime_type }) => {
                        (data, mime_type)
                    }
                    PublicSnapshotData::Json(JsonSnapshotData { data }) => (
                        serde_json::to_vec(&data).unwrap_or_default(),
                        "application/json".to_string(),
                    ),
                    PublicSnapshotData::Multipart(multipart) => multipart_to_raw(multipart),
                };
                Self::LoadSnapshot(oplog::LoadSnapshotParameters {
                    snapshot: oplog::SnapshotData { data, mime_type },
                    caller: public_caller_to_wit(params.caller),
                })
            }
            PublicAgentInvocation::ProcessOplogEntries(params) => {
                Self::ProcessOplogEntries(oplog::ProcessOplogEntriesParameters {
                    invocation_id: params.invocation_id.0.into(),
                    caller: public_caller_to_wit(params.caller),
                })
            }
            PublicAgentInvocation::ManualUpdate(ManualUpdateParameters {
                target_revision,
                requester,
            }) => Self::ManualUpdate(oplog::ManualUpdateParameters {
                target_revision: target_revision.into(),
                requester: public_caller_to_wit(requester),
            }),
            PublicAgentInvocation::WebhookDelivery(params) => {
                Self::WebhookDelivery(oplog::WebhookDeliveryParameters {
                    invocation_id: params.invocation_id.0.into(),
                    webhook_number: params.webhook_number,
                    accepted_at: timestamp_to_instant(params.accepted_at),
                    request: params.request.into(),
                    caller: public_caller_to_wit(params.caller),
                })
            }
        })
    }
}

impl TryFrom<PublicAgentInvocationResult> for oplog::AgentInvocationResult {
    type Error = String;

    fn try_from(value: PublicAgentInvocationResult) -> Result<Self, Self::Error> {
        Ok(match value {
            PublicAgentInvocationResult::AgentInitialization(AgentInvocationOutputParameters {
                output,
            }) => Self::AgentInitialization(oplog::AgentInvocationOutputParameters {
                output: encode_public_typed_schema_value(output)?,
            }),
            PublicAgentInvocationResult::AgentMethod(AgentInvocationOutputParameters {
                output,
            }) => Self::AgentMethod(oplog::AgentInvocationOutputParameters {
                output: encode_public_typed_schema_value(output)?,
            }),
            PublicAgentInvocationResult::ExternalTool(params) => {
                let result = match params.result {
                    PublicExternalToolResult::Success(result) => Ok(oplog::ToolInvocationResult {
                        result: result
                            .result
                            .map(|value| encode_public_typed_schema_value(*value))
                            .transpose()?,
                    }),
                    PublicExternalToolResult::Failure(error) => Err(encode_tool_rpc_error(error)?),
                };
                Self::ExternalTool(oplog::ExternalToolResultParameters { result })
            }
            PublicAgentInvocationResult::ManualUpdate(Empty {}) => Self::ManualUpdate,
            PublicAgentInvocationResult::LoadSnapshot(FallibleResultParameters { error }) => {
                Self::LoadSnapshot(oplog::FallibleResultParameters { error })
            }
            PublicAgentInvocationResult::SaveSnapshot(SaveSnapshotResultParameters {
                snapshot,
            }) => {
                let (snapshot_bytes, mime_type) = match snapshot {
                    PublicSnapshotData::Raw(RawSnapshotData { data, mime_type }) => {
                        (data, mime_type)
                    }
                    PublicSnapshotData::Json(JsonSnapshotData { data }) => (
                        serde_json::to_vec(&data).unwrap_or_default(),
                        "application/json".to_string(),
                    ),
                    PublicSnapshotData::Multipart(multipart) => multipart_to_raw(multipart),
                };
                Self::SaveSnapshot(oplog::SaveSnapshotResultParameters {
                    snapshot: oplog::SnapshotData {
                        data: snapshot_bytes,
                        mime_type,
                    },
                })
            }
            PublicAgentInvocationResult::ProcessOplogEntries(result) => {
                Self::ProcessOplogEntries(oplog::FallibleResultParameters {
                    error: result.error,
                })
            }
        })
    }
}
