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
use crate::services::oplog::{
    OplogPayloadDownloadError, OplogReadError, OplogReadSource, UnreadableOplog,
    read_tool_result_contract, restore_session_tool_output,
};
use golem_common::model::RecordedInvocationResult;
use golem_common::model::durable_stream::StreamSessionRecord;
use golem_common::model::oplog::payload::public_egress::{
    host_request_to_public_value, secret_revision_marker,
};
use golem_common::model::oplog::payload::types::{
    PublicInvocationAwait, PublicRpcResponse, PublicSecretDisguised, PublicSecretMacVerdict,
    PublicSecretMacVerified, PublicToolOperationTerminal, RecordedRpcResult,
    RecordedSecretHoldValue, RecordedToolResult, RemoteResultReference,
    SerializableCustomToolError, SerializableToolError, SerializableToolRpcError,
};
use golem_common::model::oplog::public_oplog_entry::AwaitedRpcParams;
use golem_common::schema::SchemaGraph;
use prost::Message;

/// The public value of a response without a stream reference. `declared` is the schema of a
/// successful tool result.
pub(super) fn host_response_to_public_value(
    response: HostResponse,
    declared: Option<SchemaGraph>,
) -> Result<TypedSchemaValue, String> {
    match response {
        HostResponse::GolemRpcInvokeAndAwait(response) => PublicRpcResponse {
            result: response.result.into_inline()?,
        }
        .into_typed_schema_value()
        .map_err(|error| error.to_string()),
        HostResponse::GolemRpcInvocationAwait(response) => PublicInvocationAwait {
            result: match response.result {
                Ok(output) => Ok(output.into_output(declared)?),
                Err(error) => Err(error),
            },
        }
        .into_typed_schema_value()
        .map_err(|error| error.to_string()),
        HostResponse::EntityInvocation(response) => {
            let terminal = response.terminal;
            PublicToolOperationTerminal {
                body_execution: terminal.body_execution,
                result: terminal.result.into_inline(declared.as_ref())?,
                admission_refusal: terminal.admission_refusal,
            }
            .into_typed_schema_value()
            .map_err(|error| error.to_string())
        }
        HostResponse::SecretDisguised(response) => PublicSecretDisguised {
            result: response
                .result
                .map(|reference| format!("‹secret {}›", reference.path.join("."))),
        }
        .into_typed_schema_value()
        .map_err(|error| error.to_string()),
        HostResponse::SecretMacVerified(response) => PublicSecretMacVerified {
            result: response.result.map(|verdict| PublicSecretMacVerdict {
                key: secret_revision_marker(&verdict.path, verdict.revision),
                valid: verdict.valid,
            }),
        }
        .into_typed_schema_value()
        .map_err(|error| error.to_string()),
        response => response
            .into_typed_schema_value()
            .map_err(|error| error.to_string()),
    }
}

/// Why an oplog entry has no public form.
#[derive(Debug)]
pub enum PublicEntryError {
    /// A stored value of the entry does not read. It keeps the entry index and the read class.
    Unreadable(UnreadableOplog),
    /// The entry has no public form.
    Other(String),
}

impl PublicEntryError {
    /// The error of a stored payload of the entry at `index` in the oplog of `owned_agent_id`.
    pub(super) fn unreadable(
        owned_agent_id: &OwnedAgentId,
        index: OplogIndex,
        error: OplogPayloadDownloadError,
    ) -> Self {
        Self::Unreadable(UnreadableOplog::of_payload(
            &owned_agent_id.agent_id,
            "public oplog entry",
            index,
            error,
        ))
    }
}

impl From<String> for PublicEntryError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

impl From<UnreadableOplog> for PublicEntryError {
    fn from(error: UnreadableOplog) -> Self {
        Self::Unreadable(error)
    }
}

impl std::fmt::Display for PublicEntryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable(error) => write!(f, "{error}"),
            Self::Other(error) => f.write_str(error),
        }
    }
}

/// An unreadable oplog is `OplogFailed`, or `RecoveryRequired` when a later read can pass. Any
/// other error is unknown.
impl From<PublicEntryError> for WorkerExecutorError {
    fn from(error: PublicEntryError) -> Self {
        match error {
            PublicEntryError::Unreadable(error) => error.into(),
            PublicEntryError::Other(error) => WorkerExecutorError::unknown(error),
        }
    }
}

/// The value of the remote result that `reference` names, for the terminal at `terminal`. A read
/// of the referenced entry or of its payload keeps its class. Any other failure is corrupt history
/// at the terminal; its text shows no stored value. The referenced entry is read only after
/// `access` allows it.
async fn public_remote_result(
    reference: &RemoteResultReference,
    terminal: OplogIndex,
    parent: Option<OplogIndex>,
    oplog_service: &Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    access: &mut impl OwnerStartAccess,
) -> Result<SchemaValue, PublicEntryError> {
    let corrupt = |detail: String| {
        PublicEntryError::Unreadable(UnreadableOplog::new(
            &owned_agent_id.agent_id,
            OplogReadError::corruption(
                OplogReadSource::Other("public remote result"),
                format!("invalid remote result at oplog index {terminal}: {detail}"),
            ),
        ))
    };
    let index = reference.index;
    if index >= terminal {
        return Err(corrupt(format!(
            "reference {index} does not precede its terminal"
        )));
    }
    access.check(index).await?;
    let entry = oplog_service
        .read_exact(
            &super::InspectionRead(()).into(),
            owned_agent_id,
            agent_mode,
            index,
            1,
        )
        .await?
        .remove(&index)
        .ok_or_else(|| corrupt(format!("referenced entry {index} is missing")))?;
    let OplogEntry::StreamSession {
        record,
        entity_parent_start_index,
        ..
    } = entry
    else {
        return Err(corrupt(format!(
            "reference {index} is not a session record"
        )));
    };
    if entity_parent_start_index != parent {
        return Err(corrupt(format!("reference {index} names another entity")));
    }
    let record: StreamSessionRecord = oplog_service
        .download_payload(owned_agent_id, agent_mode, record)
        .await
        .map_err(|error| PublicEntryError::unreadable(owned_agent_id, index, error))?;
    if !record.has_supported_format() {
        return Err(corrupt(format!(
            "reference {index} has an unsupported format"
        )));
    }
    let StreamSessionRecord::RemoteResult(record) = record else {
        return Err(corrupt(format!("reference {index} is not RemoteResult")));
    };
    if record.session_key != reference.session_key {
        return Err(corrupt(format!("reference {index} names another session")));
    }
    let undecodable = || corrupt(format!("the value at {index} does not decode"));
    let value = golem_schema::proto::golem::schema::SchemaValue::decode(record.result.as_slice())
        .map_err(|_| undecodable())?;
    let mut unknown_binding = None;
    let value =
        golem_common::schema::streaming::decode_recursive_stream_value(value, |handle, _| {
            if handle as u128 >= record.stream_mappings.len() as u128 {
                unknown_binding = Some(handle);
                return Err(String::new());
            }
            Ok(golem_common::schema::stream::SchemaValueStream::from_host_endpoint(()))
        })
        .map_err(|_| match unknown_binding {
            Some(handle) => corrupt(format!("unknown stream binding {handle} at {index}")),
            None => undecodable(),
        })?;
    Ok(crate::durable_host::durable_session::strip_streams(value))
}

/// The declared schema of the tool result that the entry at `user` holds. The contract entry is
/// read only after `access` allows it.
async fn public_declared_result(
    tool_contract: Option<OplogIndex>,
    user: OplogIndex,
    oplog_service: &Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    access: &mut impl OwnerStartAccess,
) -> Result<Option<SchemaGraph>, PublicEntryError> {
    // The read refuses a missing contract and one that does not precede its user as corrupt
    // history, without a read.
    if let Some(index) = tool_contract.filter(|index| *index < user) {
        access.check_contract(index).await?;
    }
    Ok(read_tool_result_contract(
        &(oplog_service.as_ref(), owned_agent_id, agent_mode),
        &owned_agent_id.agent_id,
        user,
        tool_contract,
    )
    .await?
    .result)
}

/// The public value of `response`, the response of the call at `start` that the terminal at
/// `terminal` records. An RPC response that refers to its remote result reads the `Start` of the
/// call after `access` allows it. The attribution of the terminal also checks this `Start`, but
/// with a retention that it reads itself, which can keep fewer entries than the retention of
/// `access` when the agent was deleted and created again in between. `tool_contract` is the entry
/// with the schema of a successful tool result.
async fn public_host_response(
    mut response: HostResponse,
    terminal: OplogIndex,
    start: OplogIndex,
    tool_contract: Option<OplogIndex>,
    oplog_service: &Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    access: &mut impl OwnerStartAccess,
) -> Result<TypedSchemaValue, PublicEntryError> {
    let has_declared_schema = match &response {
        HostResponse::EntityInvocation(response) => response.terminal.result.has_declared_schema(),
        HostResponse::GolemRpcInvocationAwait(response) => response
            .result
            .as_ref()
            .is_ok_and(|output| output.has_declared_schema()),
        _ => false,
    };
    let declared = if has_declared_schema {
        public_declared_result(
            tool_contract,
            terminal,
            oplog_service,
            owned_agent_id,
            agent_mode,
            access,
        )
        .await?
    } else {
        None
    };
    match &mut response {
        HostResponse::GolemRpcInvokeAndAwait(response) => {
            if let RecordedRpcResult::Remote(reference) = &response.result {
                access.check(start).await?;
                let entry = oplog_service
                    .read_exact(
                        &super::InspectionRead(()).into(),
                        owned_agent_id,
                        agent_mode,
                        start,
                        1,
                    )
                    .await?
                    .remove(&start);
                let Some(OplogEntry::Start {
                    parent_start_index, ..
                }) = entry
                else {
                    return Err(PublicEntryError::Other(
                        "remote result response has no Start".into(),
                    ));
                };
                response.result = RecordedRpcResult::Inline(Ok(public_remote_result(
                    reference,
                    terminal,
                    parent_start_index,
                    oplog_service,
                    owned_agent_id,
                    agent_mode,
                    access,
                )
                .await?));
            }
        }
        HostResponse::EntityInvocation(response) => {
            let result = &mut response.terminal.result;
            if let RecordedToolResult::RemoteSuccess(reference)
            | RecordedToolResult::RemoteCustomError { reference, .. } = &*result
            {
                let value = public_remote_result(
                    reference,
                    terminal,
                    Some(start),
                    oplog_service,
                    owned_agent_id,
                    agent_mode,
                    access,
                )
                .await?;
                *result = match result {
                    RecordedToolResult::RemoteCustomError { name, graph, .. } => {
                        RecordedToolResult::Failure(SerializableToolRpcError::RemoteToolError(
                            Box::new(SerializableToolError::CustomError(Box::new(
                                SerializableCustomToolError {
                                    name: std::mem::take(name),
                                    payload: TypedSchemaValue::new((**graph).clone(), value),
                                },
                            ))),
                        ))
                    }
                    _ => RecordedToolResult::Success(Some(value)),
                };
            }
        }
        _ => {}
    }
    Ok(host_response_to_public_value(response, declared)?)
}

#[async_trait]
impl PublicOplogEntryOps for PublicOplogEntry {
    async fn from_enrichment_entry<A: OwnerStartAccess>(
        oplog_index: OplogIndex,
        value: golem_common::model::oplog::OplogEnrichmentEntry,
        oplog_service: Arc<dyn OplogService>,
        components: Arc<dyn ComponentService>,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        owner_component_id: impl Into<Option<ComponentId>> + Send,
        owner_kind: OwnerKind,
        agent_type_name: Option<&AgentTypeName>,
        component_revision: ComponentRevision,
        claims: ClaimVisibility,
        pinned_plugins: Option<&[InstalledPlugin]>,
        expected_request_window: Option<&RangeInclusive<OplogIndex>>,
        access: &mut A,
    ) -> Result<Self, PublicEntryError> {
        let owner_component_id = owner_component_id.into();
        let standalone = owner_kind == OwnerKind::StandaloneTool;
        let require_component_id =
            || owner_component_id.ok_or_else(|| "entry requires a component owner".to_string());
        let value = match value {
            golem_common::model::oplog::OplogEnrichmentEntry::CreateProjection {
                timestamp,
                parameters,
            } => {
                let golem_common::model::oplog::CreateProjectionParameters {
                    agent_id,
                    agent_type_name: created_agent_type_name,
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
                    never_live,
                    mut standalone_tool,
                } = *parameters;
                if !claims.is_shown()
                    && let Some(tool) = &mut standalone_tool
                {
                    use golem_common::model::caller::PublicPrincipal;
                    for principal in [&mut tool.caller.original, &mut tool.caller.immediate] {
                        if let PublicPrincipal::User(user) = principal {
                            user.claims = None;
                        }
                    }
                }
                let metadata = if standalone {
                    None
                } else {
                    Some(
                        components
                            .get_metadata(require_component_id()?, Some(component_revision))
                            .await
                            .map_err(|err| err.to_string())?,
                    )
                };
                let plugins = if standalone {
                    pinned_plugins
                        .ok_or_else(|| "standalone owner has no activation".to_string())?
                        .to_vec()
                } else {
                    metadata
                        .as_ref()
                        .ok_or_else(|| "component owner has no metadata".to_string())?
                        .metadata
                        .owner_plugins(owner_kind, agent_type_name)
                        .unwrap_or_default()
                        .to_vec()
                };
                let initial_plugins = plugins
                    .iter()
                    .filter(|&p| initial_active_plugins.contains(&p.installation_id))
                    .cloned()
                    .map(make_plugin_installation_description)
                    .collect();

                let local_agent_config = local_agent_config
                    .into_iter()
                    .map(|lac| {
                        let typed = lac.enrich_with_type(
                            &metadata
                                .as_ref()
                                .ok_or("standalone owner cannot have agent config")?
                                .metadata,
                            owner_kind,
                            agent_type_name,
                        )?;
                        Ok::<_, String>(PublicTypedAgentConfigEntry {
                            path: typed.path,
                            value: typed.value,
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;

                return Ok(PublicOplogEntry::Create(CreateParams {
                    timestamp,
                    agent_id,
                    agent_type_name: created_agent_type_name,
                    owner_kind,
                    agent_mode,
                    component_revision,
                    env: env.into_iter().collect(),
                    environment_id,
                    created_by,
                    parent,
                    component_size,
                    initial_total_linear_memory_size,
                    initial_active_plugins: initial_plugins,
                    local_agent_config,
                    instance_id,
                    never_live,
                    standalone_tool,
                }));
            }
            golem_common::model::oplog::OplogEnrichmentEntry::Other(value) => value,
        };
        match value {
            OplogEntry::Create { .. } => Err(PublicEntryError::Other(
                "Create must be projected before enrichment".to_string(),
            )),
            OplogEntry::Start {
                timestamp,
                parent_start_index,
                function_name,
                invocation_id,
                observational_owner,
                request,
                durable_function_type,
                span_started,
                denial,
                creation_record: _,
                tool_contract,
            } => {
                let request_value = match request {
                    Some(request_payload) => Some(
                        public_host_request(
                            oplog_index,
                            request_payload,
                            tool_contract.map(|index| *index),
                            &oplog_service,
                            owned_agent_id,
                            agent_mode,
                            access,
                        )
                        .await?,
                    ),
                    None => None,
                };

                Ok(PublicOplogEntry::Start(StartParams {
                    timestamp,
                    parent_start_index,
                    function_name: function_name.to_string(),
                    invocation_id,
                    observational_owner,
                    request: request_value,
                    durable_function_type: durable_function_type.into(),
                    span_started: span_started.map(|span| public_span_started(*span)),
                    denial,
                }))
            }
            OplogEntry::End {
                timestamp,
                start_index,
                response,
                forced_commit,
                span_finished,
                span_attributes,
                tool_contract,
            } => {
                let response_value = if let Some(response_payload) = response {
                    let host_response: HostResponse = oplog_service
                        .download_payload(owned_agent_id, agent_mode, response_payload)
                        .await
                        .map_err(|error| {
                            PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                        })?;
                    Some(
                        public_host_response(
                            host_response,
                            oplog_index,
                            start_index,
                            tool_contract,
                            &oplog_service,
                            owned_agent_id,
                            agent_mode,
                            access,
                        )
                        .await?,
                    )
                } else {
                    None
                };

                Ok(PublicOplogEntry::End(EndParams {
                    timestamp,
                    start_index,
                    response: response_value,
                    forced_commit,
                    span_finished: span_finished.map(public_span_finished),
                    span_attributes: span_attributes.map(public_span_attributes),
                }))
            }
            OplogEntry::Cancelled {
                timestamp,
                start_index,
                partial,
                span_finished,
                awaited_rpc_binding: _,
            } => {
                let partial_value = if let Some(partial_payload) = partial {
                    let host_response: HostResponse = oplog_service
                        .download_payload(owned_agent_id, agent_mode, partial_payload)
                        .await
                        .map_err(|error| {
                            PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                        })?;
                    Some(
                        public_host_response(
                            host_response,
                            oplog_index,
                            start_index,
                            None,
                            &oplog_service,
                            owned_agent_id,
                            agent_mode,
                            access,
                        )
                        .await?,
                    )
                } else {
                    None
                };

                Ok(PublicOplogEntry::Cancelled(CancelledParams {
                    timestamp,
                    start_index,
                    partial: partial_value,
                    span_finished: span_finished.map(public_span_finished),
                }))
            }
            OplogEntry::CompletionDiscarded {
                timestamp,
                start_index,
            } => Ok(PublicOplogEntry::CompletionDiscarded(
                CompletionDiscardedParams {
                    timestamp,
                    start_index,
                },
            )),
            OplogEntry::CompletionDelivered {
                timestamp,
                start_index,
            } => Ok(PublicOplogEntry::CompletionDelivered(
                CompletionDeliveredParams {
                    timestamp,
                    start_index,
                },
            )),
            OplogEntry::FilesystemOrderingPoint {
                timestamp,
                anchor,
                point,
            } => Ok(PublicOplogEntry::FilesystemOrderingPoint(
                FilesystemOrderingPointParams {
                    timestamp,
                    anchor,
                    point,
                },
            )),
            OplogEntry::AgentInvocationStarted {
                timestamp,
                invocation_id: idempotency_key,
                operation,
                payload,
                trace_id,
                trace_states,
                invocation_context,
                wallet_pin,
                ancestors,
            } => {
                let invocation_payload = oplog_service
                    .download_payload(owned_agent_id, agent_mode, payload)
                    .await
                    .map_err(|error| {
                        PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                    })?
                    .with_operation(*operation)?;

                let invocation_context_stack = InvocationContextStack::from_oplog_data(
                    trace_id,
                    trace_states,
                    invocation_context,
                );
                let invocation = AgentInvocation::from_parts(
                    idempotency_key,
                    invocation_payload,
                    invocation_context_stack,
                    (*ancestors).clone(),
                );
                let public_invocation = agent_invocation_to_public(
                    components.clone(),
                    owner_component_id,
                    agent_type_name,
                    component_revision,
                    invocation,
                    claims,
                )
                .await?;

                Ok(PublicOplogEntry::AgentInvocationStarted(
                    AgentInvocationStartedParams {
                        timestamp,
                        invocation_id: idempotency_key,
                        invocation: public_invocation,
                        wallet_pin: golem_common::model::card::PublicInvocationWalletPin {
                            wallet_token: wallet_pin.wallet_token,
                            scope_card_id: wallet_pin.scope_card_id,
                        },
                        ancestors: ancestors.to_public(),
                    },
                ))
            }
            OplogEntry::AgentInvocationReturned {
                timestamp,
                invocation_id,
                result,
                method_name,
                component_revision,
            } => {
                let result = oplog_service
                    .download_payload(owned_agent_id, agent_mode, result)
                    .await
                    .map_err(|error| {
                        PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                    })?;
                Ok(PublicOplogEntry::AgentInvocationReturned(
                    golem_common::model::oplog::public_oplog_entry::AgentInvocationReturnedParams {
                        timestamp,
                        invocation_id,
                        result: result
                            .into_typed_schema_value()
                            .map_err(|error| error.to_string())?,
                        method_name,
                        component_revision,
                    },
                ))
            }
            OplogEntry::AgentInvocationFinished {
                timestamp,
                invocation_id,
                result,
                method_name,
                consumed_fuel,
                component_revision: entry_component_revision,
                awaits_settlement,
                tool_contract,
            } => {
                let invocation_result: AgentInvocationResult = match result {
                    golem_common::model::oplog::FinishedResult::Payload(payload) => {
                        let recorded: RecordedInvocationResult = oplog_service
                            .download_payload(owned_agent_id, agent_mode, payload)
                            .await
                            .map_err(|error| {
                                PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                            })?;
                        let declared = if recorded.has_declared_schema() {
                            public_declared_result(
                                tool_contract,
                                oplog_index,
                                &oplog_service,
                                owned_agent_id,
                                agent_mode,
                                access,
                            )
                            .await?
                        } else {
                            None
                        };
                        recorded.into_result(declared)?
                    }
                    golem_common::model::oplog::FinishedResult::Returned(reference) => {
                        // The resolution refuses a reference that does not precede the terminal
                        // as corrupt history, without a read.
                        if reference < oplog_index {
                            access.check(reference).await?;
                        }
                        crate::services::oplog::resolve_finished_result(
                            &(oplog_service.as_ref(), owned_agent_id, agent_mode),
                            &owned_agent_id.agent_id,
                            oplog_index,
                            invocation_id,
                            golem_common::model::oplog::FinishedResult::Returned(reference),
                            None,
                        )
                        .await
                        .map_err(|error| {
                            crate::services::oplog::unreadable_invocation_result(
                                &owned_agent_id.agent_id,
                                oplog_index,
                                reference,
                                error,
                            )
                        })?
                    }
                };

                // The entry records the revision that ran the invocation. A read that starts inside
                // a region that a revert deleted can hold another revision.
                let public_result = agent_invocation_result_to_public(
                    components.clone(),
                    owner_component_id,
                    agent_type_name,
                    entry_component_revision,
                    method_name.clone(),
                    invocation_result,
                )
                .await?;

                Ok(PublicOplogEntry::AgentInvocationFinished(
                    AgentInvocationFinishedParams {
                        timestamp,
                        invocation_id,
                        result: public_result,
                        method_name,
                        consumed_fuel,
                        component_revision: entry_component_revision,
                        awaits_settlement,
                    },
                ))
            }
            OplogEntry::AgentInvocationFailed {
                timestamp,
                invocation_id,
                error,
                start_index,
                awaits_settlement,
                ..
            } => Ok(PublicOplogEntry::AgentInvocationFailed(
                AgentInvocationFailedParams {
                    timestamp,
                    invocation_id,
                    error: error.to_string(""),
                    start_index,
                    awaits_settlement,
                },
            )),
            OplogEntry::AgentInvocationSettled {
                timestamp,
                invocation_id,
                consumed_fuel,
            } => Ok(PublicOplogEntry::AgentInvocationSettled(
                AgentInvocationSettledParams {
                    timestamp,
                    invocation_id,
                    consumed_fuel,
                },
            )),
            OplogEntry::Suspend { timestamp } => {
                Ok(PublicOplogEntry::Suspend(SuspendParams { timestamp }))
            }
            OplogEntry::Error {
                timestamp,
                kind,
                invocation_id,
                error,
                retry_from,
                retry_policy_state,
                retry_at,
                retrying_start_index,
                ..
            } => Ok(PublicOplogEntry::Error(ErrorParams {
                timestamp,
                kind,
                invocation_id,
                error: error.to_string(""),
                retry_from,
                retry_policy_state: retry_policy_state.map(Into::into),
                retry_at,
                retrying_start_index,
            })),
            OplogEntry::RecoverySucceeded { timestamp } => Ok(PublicOplogEntry::RecoverySucceeded(
                RecoverySucceededParams { timestamp },
            )),
            OplogEntry::Interrupted { timestamp } => {
                Ok(PublicOplogEntry::Interrupted(InterruptedParams {
                    timestamp,
                }))
            }
            OplogEntry::Exited { timestamp } => {
                Ok(PublicOplogEntry::Exited(ExitedParams { timestamp }))
            }
            OplogEntry::PendingAgentInvocation {
                timestamp,
                not_before,
                invocation_id: idempotency_key,
                operation,
                payload,
                trace_id,
                trace_states,
                invocation_context,
                ancestors,
                caller_waits: _,
                creation_record: _,
            } => {
                let invocation_payload = oplog_service
                    .download_payload(owned_agent_id, agent_mode, payload)
                    .await
                    .map_err(|error| {
                        PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                    })?
                    .with_operation(*operation)?;

                let invocation_context_stack = InvocationContextStack::from_oplog_data(
                    trace_id,
                    trace_states,
                    invocation_context,
                );
                let invocation = AgentInvocation::from_parts(
                    idempotency_key,
                    invocation_payload,
                    invocation_context_stack,
                    (*ancestors).clone(),
                );
                let public_invocation = agent_invocation_to_public(
                    components.clone(),
                    owner_component_id,
                    agent_type_name,
                    component_revision,
                    invocation,
                    claims,
                )
                .await?;

                Ok(PublicOplogEntry::PendingAgentInvocation(
                    PendingAgentInvocationParams {
                        timestamp,
                        not_before,
                        invocation: public_invocation,
                        ancestors: ancestors.to_public(),
                    },
                ))
            }
            OplogEntry::PendingUpdate {
                timestamp,
                description,
                update_attempt_index,
                requester,
            } => {
                let target_revision = *description.target_revision();
                let public_description = match description {
                    UpdateDescription::Automatic { .. } => {
                        PublicUpdateDescription::Automatic(Empty {})
                    }
                    UpdateDescription::SnapshotAssistedAutomatic { .. } => {
                        PublicUpdateDescription::SnapshotAssistedAutomatic(
                            SnapshotAssistedAutomaticUpdateParameters {},
                        )
                    }
                    UpdateDescription::SnapshotBased {
                        payload,
                        mime_type,
                        filesystem_snapshot,
                        ..
                    } => {
                        let bytes = oplog_service
                            .download_payload(owned_agent_id, agent_mode, payload)
                            .await
                            .map_err(|error| {
                                PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                            })?;
                        PublicUpdateDescription::SnapshotBased(SnapshotBasedUpdateParameters {
                            payload: bytes,
                            mime_type,
                            filesystem_snapshot: filesystem_snapshot.map(String::from),
                        })
                    }
                };
                Ok(PublicOplogEntry::PendingUpdate(PendingUpdateParams {
                    timestamp,
                    target_revision,
                    description: public_description,
                    update_attempt_index: update_attempt_index.unwrap_or(oplog_index),
                    requester: PublicCaller::new(&requester, claims),
                }))
            }
            OplogEntry::SuccessfulUpdate {
                timestamp,
                target_revision,
                new_component_size,
                new_total_linear_memory_size: _,
                new_active_plugins,
                snapshot_assisted_details,
                bootstrap,
            } => {
                let metadata = components
                    .get_metadata(require_component_id()?, Some(target_revision))
                    .await
                    .map_err(|err| err.to_string())?;

                let new_plugins = metadata
                    .metadata
                    .owner_plugins(owner_kind, agent_type_name)
                    .unwrap_or_default()
                    .iter()
                    .filter(|&p| new_active_plugins.contains(&p.installation_id))
                    .cloned()
                    .map(make_plugin_installation_description)
                    .collect();

                Ok(PublicOplogEntry::SuccessfulUpdate(SuccessfulUpdateParams {
                    timestamp,
                    target_revision,
                    new_component_size,
                    new_active_plugins: new_plugins,
                    snapshot_assisted_details: snapshot_assisted_details.map(|details| {
                        PublicSnapshotAssistedUpdateDetails {
                            pending_update_index: details.pending_update_index,
                            source_component_revision: details.source_component_revision,
                            source_revision_start_index: details.source_revision_start_index,
                            snapshot_index: details.snapshot_index,
                        }
                    }),
                    bootstrap,
                }))
            }
            OplogEntry::FailedUpdate {
                timestamp,
                target_revision,
                details,
                snapshot_assisted_details,
                update_attempt_index,
                snapshot_fault: _,
                failure_class,
                divergence,
            } => Ok(PublicOplogEntry::FailedUpdate(FailedUpdateParams {
                timestamp,
                target_revision,
                details,
                update_attempt_index,
                failure_class,
                divergence: match divergence {
                    Some(divergence)
                        if expected_request_window
                            .is_none_or(|window| window.contains(&divergence.oplog_index)) =>
                    {
                        Some(
                            with_expected_request(
                                divergence,
                                &oplog_service,
                                owned_agent_id,
                                agent_mode,
                            )
                            .await,
                        )
                    }
                    divergence => divergence,
                },
                snapshot_assisted_details: snapshot_assisted_details.map(|details| {
                    PublicFailedSnapshotAssistedUpdateDetails {
                        pending_update_index: details.pending_update_index,
                        source_component_revision: details.source_component_revision,
                        source_revision_start_index: details.source_revision_start_index,
                        snapshot_index: details.snapshot_index,
                    }
                }),
            })),
            OplogEntry::GrowMemory { timestamp, delta } => {
                Ok(PublicOplogEntry::GrowMemory(GrowMemoryParams {
                    timestamp,
                    delta,
                }))
            }
            OplogEntry::MemorySizeReconciled { timestamp, bytes } => {
                Ok(PublicOplogEntry::MemorySizeReconciled(
                    golem_common::model::oplog::public_oplog_entry::MemorySizeReconciledParams {
                        timestamp,
                        bytes,
                    },
                ))
            }
            OplogEntry::CreateResource {
                timestamp,
                id,
                resource_type_id,
                ..
            } => Ok(PublicOplogEntry::CreateResource(CreateResourceParams {
                timestamp,
                id,
                name: resource_type_id.name,
                owner: resource_type_id.owner,
            })),
            OplogEntry::DropResource {
                timestamp,
                id,
                resource_type_id,
                ..
            } => Ok(PublicOplogEntry::DropResource(DropResourceParams {
                timestamp,
                id,
                name: resource_type_id.name,
                owner: resource_type_id.owner,
            })),

            OplogEntry::Log {
                timestamp,
                level,
                context,
                message,
                trace_context,
                ..
            } => Ok(PublicOplogEntry::Log(LogParams {
                timestamp,
                // The owner of the entry gives the invocation: see `PublicEntryOwner`.
                invocation_id: None,
                level,
                context,
                message,
                trace_context,
            })),
            OplogEntry::Restart { timestamp } => {
                Ok(PublicOplogEntry::Restart(RestartParams { timestamp }))
            }
            OplogEntry::Resumed {
                timestamp,
                requester,
            } => Ok(PublicOplogEntry::Resumed(ResumedParams {
                timestamp,
                requester: requester.map(|requester| PublicCaller::new(&requester, claims)),
            })),
            OplogEntry::ActivatePlugin {
                timestamp,
                installation_id,
                requester,
            } => {
                let plugin_installation = if standalone {
                    pinned_plugins
                        .ok_or_else(|| "standalone owner has no activation".to_string())?
                        .iter()
                        .find(|p| p.installation_id == installation_id)
                        .cloned()
                } else {
                    components
                        .get_metadata(require_component_id()?, Some(component_revision))
                        .await
                        .map_err(|err| err.to_string())?
                        .metadata
                        .owner_plugins(owner_kind, agent_type_name)
                        .unwrap_or_default()
                        .iter()
                        .find(|p| p.installation_id == installation_id)
                        .cloned()
                }
                .ok_or("plugin not found in metadata".to_string())?;

                let desc = make_plugin_installation_description(plugin_installation);
                Ok(PublicOplogEntry::ActivatePlugin(ActivatePluginParams {
                    timestamp,
                    plugin: desc,
                    requester: PublicCaller::new(&requester, claims),
                }))
            }
            OplogEntry::DeactivatePlugin {
                timestamp,
                installation_id,
                requester,
            } => {
                let plugin_installation = if standalone {
                    pinned_plugins
                        .ok_or_else(|| "standalone owner has no activation".to_string())?
                        .iter()
                        .find(|p| p.installation_id == installation_id)
                        .cloned()
                } else {
                    components
                        .get_metadata(require_component_id()?, Some(component_revision))
                        .await
                        .map_err(|err| err.to_string())?
                        .metadata
                        .owner_plugins(owner_kind, agent_type_name)
                        .unwrap_or_default()
                        .iter()
                        .find(|p| p.installation_id == installation_id)
                        .cloned()
                }
                .ok_or("plugin not found in metadata".to_string())?;

                let desc = make_plugin_installation_description(plugin_installation);
                Ok(PublicOplogEntry::DeactivatePlugin(DeactivatePluginParams {
                    timestamp,
                    plugin: desc,
                    requester: PublicCaller::new(&requester, claims),
                }))
            }
            OplogEntry::Revert {
                timestamp,
                dropped_region,
                restored_revision,
                requester,
            } => Ok(PublicOplogEntry::Revert(RevertParams {
                timestamp,
                dropped_region,
                restored_revision,
                requester: PublicCaller::new(&requester, claims),
            })),
            OplogEntry::SimulatedCrash {
                timestamp,
                requester,
            } => Ok(PublicOplogEntry::SimulatedCrash(SimulatedCrashParams {
                timestamp,
                requester: PublicCaller::new(&requester, claims),
            })),
            OplogEntry::ResumeRequested {
                timestamp,
                requester,
            } => Ok(PublicOplogEntry::ResumeRequested(ResumeRequestedParams {
                timestamp,
                requester: PublicCaller::new(&requester, claims),
            })),
            OplogEntry::UpdateDrainStarted {
                timestamp,
                update_attempt_index,
                deadline,
            } => Ok(PublicOplogEntry::UpdateDrainStarted(
                UpdateDrainStartedParams {
                    timestamp,
                    update_attempt_index,
                    deadline,
                },
            )),
            OplogEntry::CancelPendingInvocation {
                timestamp,
                invocation_id,
                requester,
                removal_reason,
            } => Ok(PublicOplogEntry::CancelPendingInvocation(
                CancelPendingInvocationParams {
                    timestamp,
                    invocation_id,
                    requester: requester.map(|requester| PublicCaller::new(&requester, claims)),
                    removal_reason,
                },
            )),
            OplogEntry::InvocationCancelRequested {
                timestamp,
                invocation_id,
                entity_parent_start_index,
            } => Ok(PublicOplogEntry::InvocationCancelRequested(
                InvocationCancelRequestedParams {
                    timestamp,
                    invocation_id,
                    entity_parent_start_index,
                },
            )),
            OplogEntry::InvocationCancelDelivered {
                timestamp,
                invocation_id,
                ..
            } => Ok(PublicOplogEntry::InvocationCancelDelivered(
                InvocationCancelDeliveredParams {
                    timestamp,
                    invocation_id,
                },
            )),
            OplogEntry::BeginRemoteTransaction {
                timestamp,
                transaction_id,
                ..
            } => Ok(PublicOplogEntry::BeginRemoteTransaction(
                BeginRemoteTransactionParams {
                    timestamp,
                    transaction_id,
                },
            )),
            OplogEntry::PreCommitRemoteTransaction {
                timestamp,
                begin_index,
            } => Ok(PublicOplogEntry::PreCommitRemoteTransaction(
                PreCommitRemoteTransactionParams {
                    timestamp,
                    begin_index,
                },
            )),
            OplogEntry::PreRollbackRemoteTransaction {
                timestamp,
                begin_index,
            } => Ok(PublicOplogEntry::PreRollbackRemoteTransaction(
                PreRollbackRemoteTransactionParams {
                    timestamp,
                    begin_index,
                },
            )),
            OplogEntry::CommittedRemoteTransaction {
                timestamp,
                begin_index,
            } => Ok(PublicOplogEntry::CommittedRemoteTransaction(
                CommittedRemoteTransactionParams {
                    timestamp,
                    begin_index,
                },
            )),
            OplogEntry::RolledBackRemoteTransaction {
                timestamp,
                begin_index,
            } => Ok(PublicOplogEntry::RolledBackRemoteTransaction(
                RolledBackRemoteTransactionParams {
                    timestamp,
                    begin_index,
                },
            )),
            OplogEntry::Snapshot {
                timestamp,
                data,
                mime_type,
                filesystem_snapshot,
                bootstrap,
                parked_invocations,
                ..
            } => {
                let bytes: Vec<u8> = oplog_service
                    .download_payload(owned_agent_id, agent_mode, data)
                    .await
                    .map_err(|error| {
                        PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                    })?;

                let snapshot_data = raw_snapshot_to_public(RawSnapshotData {
                    data: bytes,
                    mime_type,
                });

                Ok(PublicOplogEntry::Snapshot(SnapshotParams {
                    timestamp,
                    data: snapshot_data,
                    filesystem_snapshot: filesystem_snapshot.map(String::from),
                    bootstrap,
                    parked_invocations,
                }))
            }
            OplogEntry::SnapshotConfirmed {
                timestamp,
                filesystem_snapshot,
            } => Ok(PublicOplogEntry::SnapshotConfirmed(
                SnapshotConfirmedParams {
                    timestamp,
                    filesystem_snapshot: filesystem_snapshot.into(),
                },
            )),
            OplogEntry::RpcWaiterRegistered {
                timestamp,
                invocation_id,
                waiter_agent_id,
                waiter_environment_id,
                waiter_fingerprint,
            } => Ok(PublicOplogEntry::RpcWaiterRegistered(
                RpcWaiterRegisteredParams {
                    timestamp,
                    invocation_id,
                    waiter_agent_id,
                    waiter_environment_id,
                    waiter_fingerprint,
                },
            )),
            OplogEntry::RpcWaitersWoken {
                timestamp,
                invocation_id,
            } => Ok(PublicOplogEntry::RpcWaitersWoken(RpcWaitersWokenParams {
                timestamp,
                invocation_id,
            })),
            OplogEntry::PeriodicSnapshotRejections {
                timestamp, indexes, ..
            } => Ok(PublicOplogEntry::PeriodicSnapshotRejections(
                PeriodicSnapshotRejectionsParams { timestamp, indexes },
            )),
            OplogEntry::SpanClosed {
                timestamp,
                resource_start_index,
                span_finished,
                ..
            } => Ok(PublicOplogEntry::SpanClosed(SpanClosedParams {
                timestamp,
                resource_start_index,
                span_finished: public_span_finished(span_finished),
            })),
            OplogEntry::OplogProcessorCheckpoint {
                timestamp,
                installation_id,
                source_component_revision,
                target_agent_id,
                confirmed_up_to,
                sending_up_to,
                last_batch_start,
                ..
            } => {
                let plugin_installation = if standalone {
                    pinned_plugins
                        .ok_or_else(|| "standalone owner has no activation".to_string())?
                        .iter()
                        .find(|p| p.installation_id == installation_id)
                        .cloned()
                } else {
                    components
                        .get_metadata(require_component_id()?, Some(source_component_revision))
                        .await
                        .map_err(|err| err.to_string())?
                        .metadata
                        .owner_plugins(owner_kind, agent_type_name)
                        .unwrap_or_default()
                        .iter()
                        .find(|p| p.installation_id == installation_id)
                        .cloned()
                }
                .ok_or("plugin not found in metadata".to_string())?;

                let desc = make_plugin_installation_description(plugin_installation);
                Ok(PublicOplogEntry::OplogProcessorCheckpoint(
                    OplogProcessorCheckpointParams {
                        timestamp,
                        plugin: desc,
                        source_component_revision,
                        target_agent_id,
                        confirmed_up_to,
                        sending_up_to,
                        last_batch_start,
                    },
                ))
            }
            OplogEntry::SetRetryPolicy {
                timestamp,
                invocation_id,
                policy,
                ..
            } => Ok(PublicOplogEntry::SetRetryPolicy(SetRetryPolicyParams {
                timestamp,
                invocation_id,
                policy: (*policy).into(),
            })),
            OplogEntry::RemoveRetryPolicy {
                timestamp,
                invocation_id,
                name,
                ..
            } => Ok(PublicOplogEntry::RemoveRetryPolicy(
                RemoveRetryPolicyParams {
                    timestamp,
                    invocation_id,
                    name,
                },
            )),
            OplogEntry::CardRevoked {
                timestamp,
                queued_event_index,
                card_id,
                wallet_generation,
                ..
            } => Ok(PublicOplogEntry::CardRevoked(CardRevokedParams {
                timestamp,
                queued_event_index,
                card_id,
                wallet_generation,
            })),
            OplogEntry::CardExpired {
                timestamp,
                card_id,
                wallet_generation,
                ..
            } => Ok(PublicOplogEntry::CardExpired(CardExpiredParams {
                timestamp,
                card_id,
                wallet_generation,
            })),
            OplogEntry::HostStreamFrame {
                timestamp,
                parent_start_index,
                kind,
                payload,
            } => {
                let host_request: HostRequest = oplog_service
                    .download_payload(owned_agent_id, agent_mode, payload)
                    .await
                    .map_err(|error| {
                        PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                    })?;

                Ok(PublicOplogEntry::HostStreamFrame(HostStreamFrameParams {
                    timestamp,
                    parent_start_index,
                    kind,
                    payload: host_request
                        .into_typed_schema_value()
                        .map_err(|e| e.to_string())?,
                }))
            }
            OplogEntry::StreamRegistered {
                timestamp, record, ..
            } => {
                let record = oplog_service
                    .download_payload(owned_agent_id, agent_mode, record)
                    .await
                    .map_err(|error| {
                        PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                    })?;
                Ok(PublicOplogEntry::StreamRegistered(StreamRegisteredParams {
                    timestamp,
                    record: record
                        .into_typed_schema_value()
                        .map_err(|e| e.to_string())?,
                }))
            }
            OplogEntry::ToolAttachmentControl {
                timestamp,
                attachment,
                transition,
                ..
            } => Ok(PublicOplogEntry::ToolAttachmentControl(
                golem_common::model::oplog::public_oplog_entry::ToolAttachmentControlParams {
                    timestamp,
                    attachment: attachment
                        .into_typed_schema_value()
                        .map_err(|error| error.to_string())?,
                    transition: transition
                        .into_typed_schema_value()
                        .map_err(|error| error.to_string())?,
                },
            )),
            OplogEntry::ToolAttachmentRead {
                timestamp,
                observation,
                payload,
                ..
            } => {
                let payload = match payload {
                    Some(payload) => Some(
                        oplog_service
                            .download_payload(owned_agent_id, agent_mode, payload)
                            .await
                            .map_err(|error| {
                                PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                            })?,
                    ),
                    None => None,
                };
                Ok(PublicOplogEntry::ToolAttachmentRead(
                    golem_common::model::oplog::public_oplog_entry::ToolAttachmentReadParams {
                        timestamp,
                        observation: (*observation)
                            .into_typed_schema_value()
                            .map_err(|error| error.to_string())?,
                        payload,
                    },
                ))
            }
            OplogEntry::StreamItems {
                timestamp, record, ..
            } => {
                let record = oplog_service
                    .download_payload(owned_agent_id, agent_mode, record)
                    .await
                    .map_err(|error| {
                        PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                    })?;
                Ok(PublicOplogEntry::StreamItems(StreamItemsParams {
                    timestamp,
                    record: record
                        .into_typed_schema_value()
                        .map_err(|e| e.to_string())?,
                }))
            }
            OplogEntry::StreamTerminal {
                timestamp, record, ..
            } => {
                let record = oplog_service
                    .download_payload(owned_agent_id, agent_mode, record)
                    .await
                    .map_err(|error| {
                        PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                    })?;
                Ok(PublicOplogEntry::StreamTerminal(StreamTerminalParams {
                    timestamp,
                    record: record
                        .into_typed_schema_value()
                        .map_err(|e| e.to_string())?,
                }))
            }
            OplogEntry::StreamSession {
                timestamp,
                record,
                tool_contract,
                ..
            } => {
                let mut record: StreamSessionRecord = oplog_service
                    .download_payload(owned_agent_id, agent_mode, record)
                    .await
                    .map_err(|error| {
                        PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                    })?;
                if let StreamSessionRecord::RemoteResult(result) = &mut record
                    && let Some(contract) = tool_contract
                {
                    if contract < oplog_index {
                        access.check_contract(contract).await?;
                    }
                    result.result = restore_session_tool_output(
                        &(oplog_service.as_ref(), owned_agent_id, agent_mode),
                        &owned_agent_id.agent_id,
                        oplog_index,
                        &result.result,
                        tool_contract,
                    )
                    .await?;
                }
                Ok(PublicOplogEntry::StreamSession(StreamSessionParams {
                    timestamp,
                    record: record
                        .into_typed_schema_value()
                        .map_err(|e| e.to_string())?,
                }))
            }
            OplogEntry::AwaitedRpc { timestamp, record } => {
                let record = oplog_service
                    .download_payload(owned_agent_id, agent_mode, record)
                    .await
                    .map_err(|error| {
                        PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                    })?;
                Ok(PublicOplogEntry::AwaitedRpc(AwaitedRpcParams {
                    timestamp,
                    invocation_id: record.invocation_id(),
                    record_kind: record.kind().to_string(),
                }))
            }
            OplogEntry::CardEventQueued {
                timestamp, event, ..
            } => Ok(PublicOplogEntry::CardEventQueued(CardEventQueuedParams {
                timestamp,
                event: (*event).into(),
            })),
            OplogEntry::CardInstalled {
                timestamp,
                queued_event_index,
                card,
                wallet_generation,
                ..
            } => Ok(PublicOplogEntry::CardInstalled(CardInstalledParams {
                timestamp,
                queued_event_index,
                card_id: card.card_id(),
                wallet_generation,
            })),
            OplogEntry::CardInstallFailed {
                timestamp,
                queued_event_index,
                card_id,
                reason,
                ..
            } => Ok(PublicOplogEntry::CardInstallFailed(
                CardInstallFailedParams {
                    timestamp,
                    queued_event_index,
                    card_id,
                    reason,
                },
            )),
            OplogEntry::SecretStandInCreated { timestamp, mapping } => Ok(
                PublicOplogEntry::SecretStandInCreated(SecretStandInCreatedParams {
                    timestamp,
                    secret: format!("‹secret {}›", mapping.path.join(".")),
                }),
            ),
            OplogEntry::WebhookCreated {
                timestamp,
                number,
                kind,
                options,
                creation_card,
            } => Ok(PublicOplogEntry::WebhookCreated(WebhookCreatedParams {
                timestamp,
                number,
                kind,
                options: *options,
                creation_card_id: creation_card.map(|card| card.card_id()),
            })),
            OplogEntry::PromiseCreated {
                timestamp,
                number,
                schema,
                creating_invocation_id,
                creation_card,
            } => {
                let schema = oplog_service
                    .download_payload(owned_agent_id, agent_mode, schema)
                    .await
                    .map_err(|error| {
                        PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                    })?;
                Ok(PublicOplogEntry::PromiseCreated(PromiseCreatedParams {
                    timestamp,
                    number,
                    schema,
                    creating_invocation_id,
                    creation_card_id: creation_card.map(|card| card.card_id()),
                }))
            }
            OplogEntry::ToolResultContract {
                timestamp,
                contract,
                ..
            } => {
                let contract = oplog_service
                    .download_payload(owned_agent_id, agent_mode, contract)
                    .await
                    .map_err(|error| {
                        PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                    })?;
                Ok(PublicOplogEntry::ToolResultContract(
                    ToolResultContractParams {
                        timestamp,
                        result: contract.result,
                    },
                ))
            }
            OplogEntry::WebhookClosed { timestamp, number } => {
                Ok(PublicOplogEntry::WebhookClosed(WebhookClosedParams {
                    timestamp,
                    number,
                }))
            }
            OplogEntry::PromiseCompleted {
                timestamp,
                number,
                value,
            } => {
                let value = oplog_service
                    .download_payload(owned_agent_id, agent_mode, value)
                    .await
                    .map_err(|error| {
                        PublicEntryError::unreadable(owned_agent_id, oplog_index, error)
                    })?;
                Ok(PublicOplogEntry::PromiseCompleted(PromiseCompletedParams {
                    timestamp,
                    number,
                    value,
                }))
            }
            OplogEntry::WebhookGate {
                timestamp,
                number,
                open,
            } => Ok(PublicOplogEntry::WebhookGate(WebhookGateParams {
                timestamp,
                number,
                open,
            })),
            OplogEntry::CardDerived {
                timestamp,
                card,
                wallet_generation,
                ..
            } => Ok(PublicOplogEntry::CardDerived(CardDerivedParams {
                timestamp,
                card_id: card.card_id(),
                parent_ids: card.parent_ids().to_vec(),
                wallet_generation,
            })),
            OplogEntry::CardTransferStarted {
                timestamp,
                transfer_id,
                card_id,
                target_holder,
                source_wallet_generation,
                ..
            } => Ok(PublicOplogEntry::CardTransferStarted(
                CardTransferStartedParams {
                    timestamp,
                    transfer_id,
                    card_id,
                    target_holder,
                    source_wallet_generation,
                },
            )),
            OplogEntry::CardTransferred {
                timestamp,
                transfer_id,
                source_card_id,
                installed_card_id,
                target_holder,
                target_wallet_generation,
                ..
            } => Ok(PublicOplogEntry::CardTransferred(CardTransferredParams {
                timestamp,
                transfer_id,
                source_card_id,
                installed_card_id,
                target_holder,
                target_wallet_generation,
            })),
            OplogEntry::CardRevokedCascade {
                timestamp,
                revoked_card_ids,
                local_wallet_generation,
                ..
            } => Ok(PublicOplogEntry::CardRevokedCascade(
                CardRevokedCascadeParams {
                    timestamp,
                    revoked_card_ids,
                    local_wallet_generation,
                },
            )),
            OplogEntry::CardTransferConfirmed {
                timestamp,
                transfer_id,
                source_card_id,
                installed_card_id,
                target_holder,
                ..
            } => Ok(PublicOplogEntry::CardTransferConfirmed(
                CardTransferConfirmedParams {
                    timestamp,
                    transfer_id,
                    source_card_id,
                    installed_card_id,
                    target_holder,
                },
            )),
        }
    }
}

fn make_plugin_installation_description(
    installation: InstalledPlugin,
) -> PluginInstallationDescription {
    PluginInstallationDescription {
        installation_id: installation.installation_id,
        installation_name: installation.installation_name,
        plugin_priority: installation.priority,
        plugin_name: installation.plugin_name,
        plugin_version: installation.plugin_version,
        parameters: installation.parameters,
    }
}

/// The public value of the request of the recorded `Start` at `oplog_index`.
async fn public_host_request(
    oplog_index: OplogIndex,
    request_payload: OplogPayload<HostRequest>,
    tool_contract: Option<OplogIndex>,
    oplog_service: &Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    access: &mut impl OwnerStartAccess,
) -> Result<TypedSchemaValue, PublicEntryError> {
    let host_request: HostRequest = oplog_service
        .download_payload(owned_agent_id, agent_mode, request_payload)
        .await
        .map_err(|error| PublicEntryError::unreadable(owned_agent_id, oplog_index, error))?;

    match host_request {
        HostRequest::EntityInvocation(request) => Ok(request.input),
        HostRequest::McpToolCall(request) => Ok(request.input),
        // The enrich request of an oplog processor holds the raw entries of its batch, with the
        // claims of their callers. The public form keeps only the entry indexes, so no reader of
        // the processor's oplog gets the claims.
        HostRequest::GolemApiOplogEnrich(mut inner) => {
            for (_, entry) in &mut inner.entries {
                entry.clear();
            }
            Ok(HostRequest::GolemApiOplogEnrich(inner)
                .into_typed_schema_value()
                .map_err(|error| error.to_string())?)
        }
        HostRequest::GolemToolResponseSecretHoldAdmission(request) => {
            let declared = match &request.value {
                RecordedSecretHoldValue::Success(_) => {
                    public_declared_result(
                        tool_contract,
                        oplog_index,
                        oplog_service,
                        owned_agent_id,
                        agent_mode,
                        access,
                    )
                    .await?
                }
                RecordedSecretHoldValue::CustomError(_) => None,
            };
            Ok(host_request_to_public_value(request.into(), declared)?)
        }
        other => Ok(host_request_to_public_value(other, None)?),
    }
}

/// `divergence` with the request of its expected host call, which the recorded `Start` at the
/// index of the divergence holds, projected like the request of a public `Start`. The request
/// stays unknown when the entry at the index is not a `Start` of the same function or its
/// request does not read.
pub(crate) async fn with_expected_request(
    mut divergence: Box<ReplayDivergence>,
    oplog_service: &Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
) -> Box<ReplayDivergence> {
    let ReplayStep::HostCall(expected) = &mut divergence.expected else {
        return divergence;
    };
    if expected.request.is_some() || !expected.carries_request {
        return divergence;
    }
    let index = divergence.oplog_index;
    let request = match oplog_service
        .read_exact(
            &super::InspectionRead(()).into(),
            owned_agent_id,
            agent_mode,
            index,
            1,
        )
        .await
        .map(|mut entries| entries.remove(&index))
    {
        Ok(Some(OplogEntry::Start {
            function_name,
            request: Some(request),
            tool_contract,
            ..
        })) if function_name.to_string() == expected.function_name => public_host_request(
            index,
            request,
            tool_contract.as_deref().copied(),
            oplog_service,
            owned_agent_id,
            agent_mode,
            // The reader may read the `Start`, so it may read the schema of its request.
            &mut UnrestrictedOwnerStarts,
        )
        .await
        .map_err(|error| error.to_string()),
        Ok(_) => Err(format!(
            "the entry at {index} is not a Start of {} with a request",
            expected.function_name
        )),
        Err(error) => Err(error.to_string()),
    };
    match request {
        Ok(request) => expected.request = Some(Box::new(request)),
        Err(error) => {
            tracing::error!(%index, %error, "Failed to read the expected request of a replay divergence")
        }
    }
    divergence
}
