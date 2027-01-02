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

impl RemoteInvocationRpc {
    pub fn new(
        worker_proxy: Arc<dyn WorkerProxy>,
        shard_service: Arc<dyn ShardService>,
        environment_state_service: Arc<dyn EnvironmentStateService>,
    ) -> Self {
        Self {
            worker_proxy,
            _shard_service: shard_service,
            environment_state_service,
        }
    }

    async fn invoke_session(
        &self,
        start: InvocationStart,
        mut accepted_inputs: Option<tokio::sync::oneshot::Sender<InvocationAccepted>>,
        auth_ctx: &AuthCtx,
        caller: &Caller,
    ) -> Result<DurableRpcInvocationResult, RpcError> {
        let streaming = start.allow_streams;
        let mut request = InvocationRequest {
            request: Some(invocation_request::Request::Start(start)),
        };
        let mut retry_delay = std::time::Duration::from_millis(25);
        let mut attachment_state_retries = 0;
        loop {
            let state = Arc::new(tokio::sync::Mutex::new(InvocationSessionState::default()));
            state
                .lock()
                .await
                .validate_trusted_request(&request)
                .map_err(|details| RpcError::ProtocolError { details })?;
            let (requests, receiver) = mpsc::channel(2);
            if requests.send(request.clone()).await.is_err() {
                return Err(RpcError::RemoteInternalError {
                    details: "local invocation request stream closed".into(),
                });
            }
            let mut inbound = match self
                .worker_proxy
                .invoke_agent_session(Box::pin(ReceiverStream::new(receiver)))
                .await
            {
                Ok(inbound) => inbound,
                Err(error) if !streaming => return Err(error.into()),
                Err(error) => {
                    tracing::warn!(%error, "retrying durable RPC attachment request after transport establishment failed");
                    tokio::time::sleep(retry_delay).await;
                    retry_delay = (retry_delay * 2).min(std::time::Duration::from_secs(1));
                    continue;
                }
            };
            let _requests = requests;
            let mut retry_reason = None;
            while let Some(response) = inbound.next().await {
                let response = match response {
                    Ok(response) => response,
                    Err(error) if !streaming => return Err(session_transport_failure(error)),
                    Err(error) => {
                        retry_reason = Some(error.to_string());
                        break;
                    }
                };
                state
                    .lock()
                    .await
                    .validate_response(&response)
                    .map_err(|details| RpcError::ProtocolError { details })?;
                match response.response {
                    Some(invocation_response::Response::Accepted(accepted))
                    | Some(invocation_response::Response::Ready(accepted)) => {
                        attachment_state_retries = 0;
                        if !streaming
                            && (accepted.attachment_id.is_some()
                                || !accepted.stream_mappings.is_empty())
                        {
                            return Err(RpcError::ProtocolError {
                                details: "scalar RPC accepted a stream attachment".into(),
                            });
                        }
                        if accepted.component_revision.is_some()
                            && let Some(sender) = accepted_inputs.take()
                        {
                            let _ = sender.send(accepted.clone());
                        }
                        if accepted.attachment_id.is_some() {
                            // Keep this exact attempt on ambiguous loss; only a new acceptance
                            // supplies the epoch for the next resume attempt.
                            request = InvocationRequest {
                                request: Some(invocation_request::Request::ResumeAttach(
                                    ResumeAttach {
                                        idempotency_key: accepted.idempotency_key,
                                        agent_id: accepted.agent_id,
                                        environment_id: accepted.environment_id,
                                        attachment_id: accepted.attachment_id,
                                        expected_callee_fingerprint: accepted.callee_fingerprint,
                                        expected_epoch: accepted.epoch,
                                        attempt_id: Some(uuid::Uuid::new_v4().into()),
                                        operation: ResumeOperation::Resume as i32,
                                        cursors: Vec::new(),
                                        auth_ctx: Some(auth_ctx.clone().into()),
                                        caller: Some(caller.clone().into()),
                                    },
                                )),
                            };
                        }
                    }
                    Some(invocation_response::Response::Rejected(rejected)) => {
                        confirm_terminal_response_is_last(&mut inbound, &state).await?;
                        if let Some(invocation_request::Request::ResumeAttach(resume)) =
                            &mut request.request
                            && attachment_state_retries < 2
                            && InvocationRejectionReason::try_from(rejected.reason)
                                == Ok(InvocationRejectionReason::InvalidAttachmentState)
                        {
                            resume.operation = if resume.operation == ResumeOperation::Resume as i32
                            {
                                ResumeOperation::Takeover as i32
                            } else {
                                ResumeOperation::Resume as i32
                            };
                            resume.attempt_id = Some(uuid::Uuid::new_v4().into());
                            attachment_state_retries += 1;
                            retry_reason = Some("attachment state changed".to_string());
                            break;
                        }
                        return Err(rpc_error_from_rejection(rejected));
                    }
                    Some(invocation_response::Response::Result(invocation_result)) => {
                        let value = match invocation_result.result {
                            Some(invocation_session_result::Result::MethodResult(output)) => output,
                            Some(invocation_session_result::Result::NoResult(_)) | None => {
                                return Err(RpcError::ProtocolError {
                                    details: "durable invocation returned no method result".into(),
                                });
                            }
                            Some(invocation_session_result::Result::ToolResult(_)) => {
                                return Err(RpcError::ProtocolError {
                                    details: "agent RPC returned an external-tool result".into(),
                                });
                            }
                        };
                        if !streaming && (!invocation_result.new_stream_mappings.is_empty()
                            || !golem_common::schema::streaming::proto_method_input_stream_references(&value)
                                .map_err(|details| RpcError::ProtocolError { details })?.is_empty()) {
                            return Err(RpcError::ProtocolError { details: "scalar RPC returned streams".into() });
                        }
                        let result = DurableRpcInvocationResult {
                            value,
                            output_mappings: invocation_result.new_stream_mappings,
                        };
                        let drain_state = state.clone();
                        wasmtime_wasi::runtime::spawn(async move {
                            while let Some(response) = inbound.next().await {
                                match response {
                                    Ok(response) => {
                                        if let Err(details) =
                                            drain_state.lock().await.validate_response(&response)
                                        {
                                            tracing::warn!(%details, "invalid response while draining durable RPC completion");
                                            break;
                                        }
                                        if matches!(
                                            response.response,
                                            Some(invocation_response::Response::Finished(_))
                                                | Some(invocation_response::Response::Rejected(_))
                                        ) {
                                            break;
                                        }
                                    }
                                    Err(error) => {
                                        tracing::warn!(%error, "durable RPC completion drain failed");
                                        break;
                                    }
                                }
                            }
                        });
                        return Ok(result);
                    }
                    Some(invocation_response::Response::Finished(finished)) => {
                        confirm_terminal_response_is_last(&mut inbound, &state).await?;
                        return Err(match finished.outcome {
                            Some(invocation_session_completion::Outcome::Success(_)) => {
                                RpcError::ProtocolError {
                                    details: "durable invocation completed without a result".into(),
                                }
                            }
                            _ => rpc_error_from_invocation_finished(finished),
                        });
                    }
                    Some(invocation_response::Response::AttachmentRevoked(_)) if streaming => {
                        retry_reason = Some("attachment revoked".to_string());
                        break;
                    }
                    Some(invocation_response::Response::OutputItem(_))
                    | Some(invocation_response::Response::StreamEnd(_))
                    | Some(invocation_response::Response::InputAck(_))
                        if streaming => {}
                    Some(_) => {
                        return Err(RpcError::ProtocolError {
                            details: "scalar RPC received a stream frame".into(),
                        });
                    }
                    None => unreachable!("response state validation rejects empty frames"),
                }
            }
            let reason = retry_reason
                .as_deref()
                .unwrap_or("durable invocation response ended before publishing a result");
            if !streaming {
                return Err(RpcError::RemoteInternalError {
                    details: reason.into(),
                });
            }
            tracing::warn!(
                reason,
                "retrying durable RPC attachment after ambiguous response loss"
            );
            tokio::time::sleep(retry_delay).await;
            retry_delay = (retry_delay * 2).min(std::time::Duration::from_secs(1));
        }
    }
}

/// Rpc implementation simply calling the public Golem Worker API for invocation
#[async_trait]
#[golem_async_trait::region_simple]
impl Rpc for RemoteInvocationRpc {
    async fn admit_external_tool(
        &self,
        start: InvocationStart,
    ) -> Result<InvocationAccepted, RpcError> {
        let request = InvocationRequest {
            request: Some(invocation_request::Request::Start(start)),
        };
        let mut state = InvocationSessionState::default();
        state
            .validate_trusted_request(&request)
            .map_err(|details| RpcError::ProtocolError { details })?;
        let mut inbound = self
            .worker_proxy
            .invoke_agent_session(Box::pin(tokio_stream::iter([request])))
            .await?;
        let response = inbound
            .next()
            .await
            .ok_or_else(|| RpcError::RemoteInternalError {
                details: "tool invocation ended before committed acceptance".into(),
            })?
            .map_err(session_transport_failure)?;
        state
            .validate_response(&response)
            .map_err(|details| RpcError::ProtocolError { details })?;
        match response.response {
            Some(invocation_response::Response::Accepted(accepted)) => Ok(accepted),
            Some(invocation_response::Response::Rejected(rejected)) => {
                Err(rpc_error_from_rejection(rejected))
            }
            Some(invocation_response::Response::Finished(finished)) => {
                Err(rpc_error_from_invocation_finished(finished))
            }
            _ => Err(RpcError::ProtocolError {
                details: "unexpected response before tool acceptance".into(),
            }),
        }
    }

    async fn relay_awaited_rpc(
        &self,
        request: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result,
        WorkerExecutorError,
    > {
        self.worker_proxy
            .relay_awaited_rpc(request)
            .await
            .map_err(|error| match error {
                WorkerProxyError::InternalError(error) => error,
                other => WorkerExecutorError::runtime(other.to_string()),
            })
    }

    async fn invocation_handle(
        &self,
        invocation_id: &golem_common::model::OwnedInvocationId,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        operation: InvocationHandleOperation,
        auth: &AuthCtx,
        known_contracts: &[[u8; 32]],
    ) -> Result<InvocationHandleSuccess, WorkerExecutorError> {
        let environment_id = invocation_handle_environment(&caller.immediate)?;
        let owner = invocation_handle_owner(
            invocation_id,
            environment_id,
            self.environment_state_service.as_ref(),
        )
        .await?;
        self.worker_proxy
            .invocation_handle(
                golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleRequest {
                    agent_id: Some(owner.into()),
                    environment_id: Some(environment_id.into()),
                    invocation_id: Some(invocation_id.id().0.into()),
                    caller: Some(caller.clone().into()),
                    auth_ctx: Some(auth.clone().into()),
                    operation: operation as i32,
                    ancestors: Some(ancestors.into()),
                    known_contract_digests: known_contracts
                        .iter()
                        .map(|digest| digest.to_vec())
                        .collect(),
                },
            )
            .await
            .map_err(|error| tool_handle_error(invocation_id, error.into()))
    }

    async fn wake_waiter(
        &self,
        waiter: &crate::services::rpc_waiters::RpcWaiter,
    ) -> Result<(), WorkerExecutorError> {
        match self
            .worker_proxy
            .wake_rpc_waiter(&waiter.owned_agent_id, waiter.fingerprint)
            .await
        {
            // A waiter deleted, or replaced by another incarnation, no longer waits.
            Err(WorkerProxyError::NotFound(_))
            | Err(WorkerProxyError::InternalError(WorkerExecutorError::AgentNotFound { .. })) => {
                Ok(())
            }
            result => result.map_err(Into::into),
        }
    }

    async fn schedule_invocation(
        &self,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: AgentFingerprint,
        request_key: InvocationRequestKey,
        invocation: AgentInvocation,
        scheduled_at: jiff::Timestamp,
        self_agent_id: &AgentId,
        auth_ctx: &AuthCtx,
    ) -> Result<(), RpcError> {
        let (start, idempotency_key) = scheduled_invocation_start(
            owned_agent_id,
            expected_fingerprint,
            request_key,
            invocation,
            scheduled_at,
            self_agent_id,
            auth_ctx,
        )?;
        let request = InvocationRequest {
            request: Some(invocation_request::Request::Start(start.clone())),
        };
        let state = Arc::new(tokio::sync::Mutex::new(InvocationSessionState::default()));
        state
            .lock()
            .await
            .validate_trusted_request(&request)
            .map_err(|details| RpcError::ProtocolError { details })?;
        let mut inbound = self
            .worker_proxy
            .invoke_agent_session(Box::pin(tokio_stream::iter([request])))
            .await?;
        if let Some(response) = inbound.next().await {
            let response = response.map_err(session_transport_failure)?;
            state
                .lock()
                .await
                .validate_response(&response)
                .map_err(|details| RpcError::ProtocolError { details })?;
            match response.response {
                Some(invocation_response::Response::Accepted(accepted)) => {
                    if accepted.agent_id != Some(owned_agent_id.agent_id().into())
                        || accepted.idempotency_key != Some(idempotency_key.into())
                        || accepted.method_name != start.method_name
                    {
                        return Err(RpcError::ProtocolError {
                            details: "scheduled invocation acceptance does not match the target invocation".to_string(),
                        });
                    }
                    return Ok(());
                }
                Some(invocation_response::Response::Rejected(rejected)) => {
                    confirm_terminal_response_is_last(&mut inbound, &state).await?;
                    return Err(rpc_error_from_rejection(rejected));
                }
                Some(invocation_response::Response::Finished(finished)) => {
                    return Err(rpc_error_from_invocation_finished(finished));
                }
                _ => {
                    return Err(RpcError::ProtocolError {
                        details: "unexpected response before scheduled invocation acceptance"
                            .to_string(),
                    });
                }
            }
        }
        Err(RpcError::RemoteInternalError {
            details: "scheduled invocation response ended before committed acceptance".to_string(),
        })
    }

    async fn create_and_initialize(
        &self,
        target: ResolvedTarget,
        exclusive: bool,
        _self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, WorkerExecutorError> {
        let owned_agent_id = &target.owned_agent_id;
        let fingerprint = self
            .worker_proxy
            .create(
                &target,
                exclusive,
                self_agent_id,
                HashMap::from_iter(self_env.to_vec()),
                self_stack,
                config,
                caller.clone(),
                ancestors,
                parent_invocation,
                auth_ctx,
                Some(idempotency_key),
            )
            .await
            .map_err(|error| match error {
                WorkerProxyError::Unauthorized(details) => {
                    WorkerExecutorError::permission_denied(details)
                }
                other => other.into(),
            })?;
        Ok(Box::new(LoggingDemand::new(
            owned_agent_id.agent_id(),
            fingerprint,
        )))
    }

    async fn create_demand(
        &self,
        target: ResolvedTarget,
        method_name: &str,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
        _self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
    ) -> Result<Box<dyn RpcDemand>, RpcError> {
        let owned_agent_id = &target.owned_agent_id;
        debug!("Ensuring remote target worker exists");

        let caller = caller.clone();

        let fingerprint = self
            .worker_proxy
            .prepare(
                &target,
                method_name,
                invocation,
                self_agent_id,
                HashMap::from_iter(self_env.to_vec()),
                self_stack,
                config,
                caller,
                ancestors,
                parent_invocation,
                auth_ctx,
                // The receiving executor checks a fresh ephemeral instance against the same owner
                // key the caller derived it from.
                idempotency_key
                    .map(|key| InvocationRequestKey::Internal(key).owner_key(method_name)),
                freshness_disposition,
            )
            .await?;

        Ok(Box::new(LoggingDemand::new(
            owned_agent_id.agent_id(),
            fingerprint,
        )))
    }

    async fn invoke_and_await(
        &self,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        _self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        scope_card: Option<ScopeCard>,
        awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<SchemaValue, RpcError> {
        let owned_agent_id = &target.owned_agent_id;
        if let Some(proof) = awaited_rpc_proof {
            let fingerprint =
                expected_callee_fingerprint.ok_or_else(|| RpcError::ProtocolError {
                    details: "an awaited RPC proof requires an exact target incarnation".into(),
                })?;
            let key = idempotency_key.ok_or_else(|| RpcError::ProtocolError {
                details: "an awaited RPC proof requires an internal dispatch key".into(),
            })?;
            let start = InvocationStart {
                target: Some(golem_api_grpc::proto::golem::worker::AgentTarget {
                    target: Some(
                        golem_api_grpc::proto::golem::worker::agent_target::Target::Id(
                            owned_agent_id.agent_id.into(),
                        ),
                    ),
                }),
                method_name: Some(method_name),
                input: Some(
                    method_parameters
                        .try_into()
                        .map_err(|details| RpcError::ProtocolError { details })?,
                ),
                request_key: Some(InvocationRequestKey::Internal(key.clone()).into()),
                idempotency_key: Some(key.into()),
                expected_callee_fingerprint: Some(fingerprint.0.into()),
                awaited_rpc_proof: Some(proof.into_dispatch_wire()),
                ancestors: Some(ancestors.into()),
                parent_invocation: Some(parent_invocation.into()),
                context: Some(golem_api_grpc::proto::golem::worker::InvocationContext {
                    parent: Some((*self_agent_id).into()),
                    env: HashMap::from_iter(self_env.to_vec()),
                    tracing: Some(self_stack.into()),
                }),
                auth_ctx: Some(auth_ctx.clone().into()),
                caller: Some(caller.clone().into()),
                environment_id: Some(owned_agent_id.environment_id.into()),
                config: config.into_iter().map(Into::into).collect(),
                mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
                freshness_disposition:
                    golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                        as i32,
                scope_card: scope_card
                    .as_ref()
                    .map(TryInto::try_into)
                    .transpose()
                    .map_err(|details| RpcError::ProtocolError { details })?,
                ..Default::default()
            };
            let result = self.invoke_session(start, None, auth_ctx, caller).await?;
            if !result.output_mappings.is_empty() {
                return Err(RpcError::ProtocolError {
                    details: "scalar RPC returned stream mappings".into(),
                });
            }
            return result
                .value
                .try_into()
                .map_err(|details| RpcError::ProtocolError { details });
        }
        let caller = caller.clone();
        let output = self
            .worker_proxy
            .invoke_agent(
                &target,
                method_name,
                method_parameters,
                AgentInvocationMode::Await,
                None,
                idempotency_key,
                freshness_disposition,
                expected_callee_fingerprint,
                *self_agent_id,
                HashMap::from_iter(self_env.to_vec()),
                self_stack,
                config,
                caller,
                ancestors,
                parent_invocation,
                owned_agent_id.environment_id,
                auth_ctx,
                scope_card,
                false,
            )
            .await?;

        match output.result {
            golem_common::model::AgentInvocationResult::AgentMethod { output } => Ok(output),
            _ => Err(RpcError::RemoteInternalError {
                details:
                    "Expected a result from agent invoke_and_await but got a non-method result"
                        .to_string(),
            }),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn invoke_and_await_streaming(
        &self,
        target: ResolvedTarget,
        idempotency_key: IdempotencyKey,
        method_name: String,
        method_parameters: ProtoSchemaValue,
        input_mappings: Vec<DurableStreamMapping>,
        expected_callee_fingerprint: AgentFingerprint,
        attempt_id: uuid::Uuid,
        origin_invocation: StreamInvocationIdentity,
        accepted_inputs: tokio::sync::oneshot::Sender<InvocationAccepted>,
        _self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        scope_card: Option<ScopeCard>,
        awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<DurableRpcInvocationResult, RpcError> {
        let owned_agent_id = &target.owned_agent_id;
        let proto_target = target.to_proto()?;
        let start = InvocationRequest {
            request: Some(invocation_request::Request::Start(InvocationStart {
                requires_own_record: false,
                awaited_rpc_proof: awaited_rpc_proof
                    .map(golem_common::model::oplog::AwaitedRpcProof::into_dispatch_wire),
                target: Some(proto_target.target),
                constructor: proto_target.constructor,
                component_id: proto_target.component_id,
                method_name: Some(method_name),
                captured_method_input: None,
                allow_streams: true,
                input: Some(method_parameters),
                request_key: Some(InvocationRequestKey::Internal(idempotency_key.clone()).into()),
                idempotency_key: Some(idempotency_key.into()),
                context: Some(golem_api_grpc::proto::golem::worker::InvocationContext {
                    parent: Some((*self_agent_id).into()),
                    env: HashMap::from_iter(self_env.to_vec()),
                    tracing: Some(self_stack.into()),
                }),
                auth_ctx: Some(auth_ctx.clone().into()),
                caller: Some(caller.clone().into()),
                environment_id: Some(owned_agent_id.environment_id.into()),
                config: config.into_iter().map(Into::into).collect(),
                component_owner_account_id: None,
                mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
                schedule_at: None,
                freshness_disposition:
                    golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                        as i32,
                attempt_id: Some(attempt_id.into()),
                expected_callee_fingerprint: Some(expected_callee_fingerprint.0.into()),
                durable_input_mappings: input_mappings,
                origin_invocation: Some(origin_invocation),
                scope_card: scope_card
                    .as_ref()
                    .map(golem_api_grpc::proto::golem::worker::EncodedScopeCard::try_from)
                    .transpose()
                    .map_err(|details| RpcError::ProtocolError { details })?,
                external_tool: None,
                ancestors: Some(ancestors.into()),
                parent_invocation: Some(parent_invocation.into()),
            })),
        };
        let Some(invocation_request::Request::Start(start)) = start.request else {
            unreachable!()
        };
        self.invoke_session(start, Some(accepted_inputs), auth_ctx, caller)
            .await
    }

    async fn control_durable_stream_attachment(
        &self,
        request: StreamAttachmentControlRequest,
        auth_ctx: &AuthCtx,
    ) -> Result<bool, DurableStreamRemoteError<RpcError>> {
        self.worker_proxy
            .control_durable_stream_attachment(request, auth_ctx)
            .await
            .map_err(|error| error.map_other(RpcError::from))
    }

    async fn read_durable_stream_segment(
        &self,
        request: DurableStreamReadRequest,
        auth_ctx: &AuthCtx,
    ) -> Result<Vec<u8>, DurableStreamRemoteError<RpcError>> {
        self.worker_proxy
            .read_durable_stream_segment(request, auth_ctx)
            .await
            .map_err(|error| error.map_other(Into::into))
    }

    async fn invoke(
        &self,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        _self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
    ) -> Result<(), RpcError> {
        let owned_agent_id = &target.owned_agent_id;
        let caller = caller.clone();
        self.worker_proxy
            .invoke_agent(
                &target,
                method_name,
                method_parameters,
                AgentInvocationMode::Schedule,
                None,
                idempotency_key,
                freshness_disposition,
                expected_callee_fingerprint,
                *self_agent_id,
                HashMap::from_iter(self_env.to_vec()),
                self_stack,
                config,
                caller,
                ancestors,
                parent_invocation,
                owned_agent_id.environment_id,
                auth_ctx,
                None,
                true,
            )
            .await?;

        Ok(())
    }
}

async fn confirm_terminal_response_is_last(
    inbound: &mut InvocationResponseStream,
    state: &Arc<tokio::sync::Mutex<InvocationSessionState>>,
) -> Result<(), RpcError> {
    match inbound.next().await {
        None => Ok(()),
        Some(Err(error)) => Err(session_transport_failure(error)),
        Some(Ok(response)) => {
            let details = state.lock().await.validate_response(&response).unwrap_err();
            Err(RpcError::ProtocolError { details })
        }
    }
}

/// A transport failure of an open invocation session. The target may have committed the request,
/// so the caller retries with the same key instead of taking it as the target's answer.
fn session_transport_failure(status: tonic::Status) -> RpcError {
    RpcError::RemoteInternalError {
        details: format!("invocation session failed: {status}"),
    }
}

pub(super) fn rpc_error_from_rejection(rejected: InvocationRejected) -> RpcError {
    // A reused key of a cancelled invocation is rejected before acceptance; it keeps the
    // permanent `cancelled` error of a finished one. A reentrant call is permanent too, and a
    // full pending bound and a lost reservation are transient, so the caller repairs them with
    // the same key.
    if let Some(worker_error) = &rejected.worker_error
        && let Ok(
            error @ (WorkerExecutorError::InvocationCancelled
            | WorkerExecutorError::ReentrantCall { .. }
            | WorkerExecutorError::PendingBoundFull { .. }
            | WorkerExecutorError::AwaitedRpcReservationLost { .. }),
        ) = WorkerExecutorError::try_from(worker_error.clone())
    {
        return error.into();
    }
    match InvocationRejectionReason::try_from(rejected.reason)
        .unwrap_or(InvocationRejectionReason::Internal)
    {
        InvocationRejectionReason::Unauthorized => RpcError::Denied {
            details: rejected.error,
        },
        InvocationRejectionReason::NotFound => RpcError::NotFound {
            details: rejected.error,
        },
        InvocationRejectionReason::Internal => RpcError::RemoteInternalError {
            details: rejected.error,
        },
        _ => RpcError::ProtocolError {
            details: rejected.error,
        },
    }
}

fn rpc_error_from_invocation_finished(
    finished: golem_api_grpc::proto::golem::worker::InvocationSessionCompletion,
) -> RpcError {
    match finished.outcome {
        Some(invocation_session_completion::Outcome::Failure(failure)) => {
            rpc_error_from_failure(failure)
        }
        Some(invocation_session_completion::Outcome::Success(_)) => RpcError::ProtocolError {
            details: "invocation completed successfully before publishing a result".to_string(),
        },
        None => RpcError::ProtocolError {
            details: "invocation completion has no outcome".to_string(),
        },
    }
}

/// The start request that schedules `invocation` on a target that another executor owns. The
/// scheduling agent is the parent of the call, also when one of its tools scheduled it.
pub(super) fn scheduled_invocation_start(
    owned_agent_id: &OwnedAgentId,
    expected_fingerprint: AgentFingerprint,
    request_key: InvocationRequestKey,
    invocation: AgentInvocation,
    scheduled_at: jiff::Timestamp,
    self_agent_id: &AgentId,
    auth_ctx: &AuthCtx,
) -> Result<(InvocationStart, golem_common::model::InvocationId), RpcError> {
    let AgentInvocation::AgentMethod {
        idempotency_key,
        method_name,
        input,
        invocation_context,
        caller,
        parent_invocation,
        scope_card,
        ..
    } = invocation
    else {
        return Err(RpcError::ProtocolError {
            details: "guest scheduling requires an agent method invocation".to_string(),
        });
    };
    let parent = Some((*self_agent_id).into());
    let input = match input {
        golem_common::model::agent::AgentMethodInput::Native(input) => input
            .decode(|_, _| Err("live streams cannot be used in scheduled invocations".into()))
            .map_err(|details| RpcError::ProtocolError { details })?,
        _ => {
            return Err(RpcError::ProtocolError {
                details: "guest scheduling requires native method input".into(),
            });
        }
    };
    let start = InvocationStart {
        requires_own_record: false,
        awaited_rpc_proof: None,
        target: Some(golem_api_grpc::proto::golem::worker::AgentTarget {
            target: Some(
                golem_api_grpc::proto::golem::worker::agent_target::Target::Id(
                    owned_agent_id.agent_id().into(),
                ),
            ),
        }),
        constructor: None,
        component_id: None,
        method_name: Some(method_name),
        captured_method_input: None,
        allow_streams: false,
        input: Some(input.try_into().map_err(|error| RpcError::ProtocolError {
            details: format!("scheduled input cannot cross the remote worker boundary: {error}"),
        })?),
        idempotency_key: Some(IdempotencyKey::from_uuid(idempotency_key.0).into()),
        request_key: Some(request_key.into()),
        context: Some(golem_api_grpc::proto::golem::worker::InvocationContext {
            parent,
            env: HashMap::new(),
            tracing: Some(invocation_context.into()),
        }),
        auth_ctx: Some(auth_ctx.clone().into()),
        caller: Some(caller.into()),
        environment_id: Some(owned_agent_id.environment_id.into()),
        config: Vec::new(),
        component_owner_account_id: None,
        mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Schedule as i32,
        schedule_at: Some(prost_types::Timestamp {
            seconds: scheduled_at.as_nanosecond().div_euclid(1_000_000_000) as i64,
            nanos: scheduled_at.as_nanosecond().rem_euclid(1_000_000_000) as i32,
        }),
        freshness_disposition:
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist as i32,
        attempt_id: None,
        expected_callee_fingerprint: Some(expected_fingerprint.0.into()),
        durable_input_mappings: Vec::new(),
        origin_invocation: None,
        scope_card: scope_card
            .as_ref()
            .map(golem_api_grpc::proto::golem::worker::EncodedScopeCard::try_from)
            .transpose()
            .map_err(|details| RpcError::ProtocolError { details })?,
        external_tool: None,
        // A scheduled invocation runs on its own: it descends from no running call.
        ancestors: None,
        parent_invocation: parent_invocation.as_ref().map(Into::into),
    };
    Ok((start, idempotency_key))
}
