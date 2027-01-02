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

use crate::WrapRpcFn;
use async_trait::async_trait;
use golem_api_grpc::proto::golem::worker::{
    AwaitedRpcRelayRequest, DurableStreamMapping, InvocationAccepted, StreamInvocationIdentity,
    awaited_rpc_relay_response,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    InvocationHandleOperation, InvocationHandleSuccess,
};
use golem_common::base_model::InvocationAncestors;
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentConfigEntryDto, InvocationFreshnessDisposition};
use golem_common::model::caller::Caller;
use golem_common::model::card::ScopeCard;
use golem_common::model::durable_stream::{
    DurableStreamReadRequest, StreamAttachmentControlRequest,
};
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::AwaitedRpcProof;
use golem_common::model::{
    AgentFingerprint, AgentId, AgentInvocation, IdempotencyKey, InvocationRequestKey, OwnedAgentId,
    OwnedInvocationId,
};
use golem_common::schema::SchemaValue;
use golem_schema::proto::golem::schema::SchemaValue as ProtoSchemaValue;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_worker_executor::services::rpc::{
    DurableRpcInvocationResult, DurableStreamRemoteError, Rpc, RpcDemand, RpcError,
};
use golem_worker_executor::services::rpc_waiters::RpcWaiter;
use golem_worker_executor::worker::target::ResolvedTarget;
use std::sync::Arc;

/// The operations of a [`DecoratedRpc`]. Each one gets the wrapped RPC service as `inner`, and
/// calls the same operation of `inner` by default, so a decorator overrides only the operations
/// it changes.
///
/// Segment reads and attachment control delegate to the wrapped service, so accepted streams
/// keep their production routing.
#[async_trait]
#[allow(clippy::too_many_arguments)]
pub trait RpcDecorator: Send + Sync + 'static {
    /// The value of `TestExecutorOverrides::wrap_rpc` that runs this decorator over the
    /// executor's RPC service.
    fn wrap_rpc(self: Arc<Self>) -> Arc<WrapRpcFn>
    where
        Self: Sized,
    {
        Arc::new(move |inner| Arc::new(DecoratedRpc::new(self.clone(), inner)))
    }

    async fn admit_external_tool(
        &self,
        inner: &dyn Rpc,
        request: golem_api_grpc::proto::golem::worker::InvocationStart,
    ) -> Result<golem_api_grpc::proto::golem::worker::InvocationAccepted, RpcError> {
        inner.admit_external_tool(request).await
    }

    async fn control_durable_stream_attachment(
        &self,
        inner: &dyn Rpc,
        request: StreamAttachmentControlRequest,
        auth_ctx: &AuthCtx,
    ) -> Result<bool, DurableStreamRemoteError<RpcError>> {
        inner
            .control_durable_stream_attachment(request, auth_ctx)
            .await
    }

    async fn read_durable_stream_segment(
        &self,
        inner: &dyn Rpc,
        request: DurableStreamReadRequest,
        auth_ctx: &AuthCtx,
    ) -> Result<Vec<u8>, DurableStreamRemoteError<RpcError>> {
        inner.read_durable_stream_segment(request, auth_ctx).await
    }

    async fn relay_awaited_rpc(
        &self,
        inner: &dyn Rpc,
        request: AwaitedRpcRelayRequest,
    ) -> Result<awaited_rpc_relay_response::Result, WorkerExecutorError> {
        inner.relay_awaited_rpc(request).await
    }

    async fn wake_waiter(
        &self,
        inner: &dyn Rpc,
        waiter: &RpcWaiter,
    ) -> Result<(), WorkerExecutorError> {
        inner.wake_waiter(waiter).await
    }

    async fn invocation_handle(
        &self,
        inner: &dyn Rpc,
        invocation_id: &OwnedInvocationId,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        operation: InvocationHandleOperation,
        auth: &AuthCtx,
        known_contracts: &[[u8; 32]],
    ) -> Result<InvocationHandleSuccess, WorkerExecutorError> {
        inner
            .invocation_handle(
                invocation_id,
                caller,
                ancestors,
                operation,
                auth,
                known_contracts,
            )
            .await
    }

    async fn schedule_invocation(
        &self,
        inner: &dyn Rpc,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: AgentFingerprint,
        request_key: InvocationRequestKey,
        invocation: AgentInvocation,
        scheduled_at: jiff::Timestamp,
        self_agent_id: &AgentId,
        auth_ctx: &AuthCtx,
    ) -> Result<(), RpcError> {
        inner
            .schedule_invocation(
                owned_agent_id,
                expected_fingerprint,
                request_key,
                invocation,
                scheduled_at,
                self_agent_id,
                auth_ctx,
            )
            .await
    }

    async fn create_and_initialize(
        &self,
        inner: &dyn Rpc,
        target: ResolvedTarget,
        exclusive: bool,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, WorkerExecutorError> {
        inner
            .create_and_initialize(
                target,
                exclusive,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                idempotency_key,
            )
            .await
    }

    async fn create_demand(
        &self,
        inner: &dyn Rpc,
        target: ResolvedTarget,
        method_name: &str,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
    ) -> Result<Box<dyn RpcDemand>, RpcError> {
        inner
            .create_demand(
                target,
                method_name,
                invocation,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                idempotency_key,
                freshness_disposition,
            )
            .await
    }

    async fn invoke_and_await(
        &self,
        inner: &dyn Rpc,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        scope_card: Option<ScopeCard>,
        awaited_rpc_proof: Option<AwaitedRpcProof>,
    ) -> Result<SchemaValue, RpcError> {
        inner
            .invoke_and_await(
                target,
                idempotency_key,
                freshness_disposition,
                expected_callee_fingerprint,
                method_name,
                method_parameters,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                scope_card,
                awaited_rpc_proof,
            )
            .await
    }

    async fn invoke_and_await_streaming(
        &self,
        inner: &dyn Rpc,
        target: ResolvedTarget,
        idempotency_key: IdempotencyKey,
        method_name: String,
        method_parameters: ProtoSchemaValue,
        input_mappings: Vec<DurableStreamMapping>,
        expected_callee_fingerprint: AgentFingerprint,
        attempt_id: uuid::Uuid,
        origin_invocation: StreamInvocationIdentity,
        accepted_inputs: tokio::sync::oneshot::Sender<InvocationAccepted>,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        scope_card: Option<ScopeCard>,
        awaited_rpc_proof: Option<AwaitedRpcProof>,
    ) -> Result<DurableRpcInvocationResult, RpcError> {
        inner
            .invoke_and_await_streaming(
                target,
                idempotency_key,
                method_name,
                method_parameters,
                input_mappings,
                expected_callee_fingerprint,
                attempt_id,
                origin_invocation,
                accepted_inputs,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                scope_card,
                awaited_rpc_proof,
            )
            .await
    }

    async fn invoke(
        &self,
        inner: &dyn Rpc,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
    ) -> Result<(), RpcError> {
        inner
            .invoke(
                target,
                idempotency_key,
                freshness_disposition,
                expected_callee_fingerprint,
                method_name,
                method_parameters,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
            )
            .await
    }
}

/// An RPC service that runs the operations of its [`RpcDecorator`] over the wrapped one.
pub struct DecoratedRpc<D> {
    decorator: Arc<D>,
    inner: Arc<dyn Rpc>,
}

impl<D> DecoratedRpc<D> {
    pub fn new(decorator: Arc<D>, inner: Arc<dyn Rpc>) -> Self {
        Self { decorator, inner }
    }
}

/// A test reads its decorator's state through the RPC service.
impl<D> std::ops::Deref for DecoratedRpc<D> {
    type Target = D;

    fn deref(&self) -> &D {
        &self.decorator
    }
}

#[async_trait]
impl<D: RpcDecorator> Rpc for DecoratedRpc<D> {
    async fn admit_external_tool(
        &self,
        request: golem_api_grpc::proto::golem::worker::InvocationStart,
    ) -> Result<golem_api_grpc::proto::golem::worker::InvocationAccepted, RpcError> {
        self.decorator
            .admit_external_tool(&*self.inner, request)
            .await
    }

    async fn control_durable_stream_attachment(
        &self,
        request: StreamAttachmentControlRequest,
        auth_ctx: &AuthCtx,
    ) -> Result<bool, DurableStreamRemoteError<RpcError>> {
        self.decorator
            .control_durable_stream_attachment(&*self.inner, request, auth_ctx)
            .await
    }

    async fn read_durable_stream_segment(
        &self,
        request: DurableStreamReadRequest,
        auth_ctx: &AuthCtx,
    ) -> Result<Vec<u8>, DurableStreamRemoteError<RpcError>> {
        self.decorator
            .read_durable_stream_segment(&*self.inner, request, auth_ctx)
            .await
    }

    async fn relay_awaited_rpc(
        &self,
        request: AwaitedRpcRelayRequest,
    ) -> Result<awaited_rpc_relay_response::Result, WorkerExecutorError> {
        self.decorator
            .relay_awaited_rpc(&*self.inner, request)
            .await
    }

    async fn wake_waiter(&self, waiter: &RpcWaiter) -> Result<(), WorkerExecutorError> {
        self.decorator.wake_waiter(&*self.inner, waiter).await
    }

    async fn invocation_handle(
        &self,
        invocation_id: &OwnedInvocationId,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        operation: InvocationHandleOperation,
        auth: &AuthCtx,
        known_contracts: &[[u8; 32]],
    ) -> Result<InvocationHandleSuccess, WorkerExecutorError> {
        self.decorator
            .invocation_handle(
                &*self.inner,
                invocation_id,
                caller,
                ancestors,
                operation,
                auth,
                known_contracts,
            )
            .await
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
        self.decorator
            .schedule_invocation(
                &*self.inner,
                owned_agent_id,
                expected_fingerprint,
                request_key,
                invocation,
                scheduled_at,
                self_agent_id,
                auth_ctx,
            )
            .await
    }

    async fn create_and_initialize(
        &self,
        target: ResolvedTarget,
        exclusive: bool,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, WorkerExecutorError> {
        self.decorator
            .create_and_initialize(
                &*self.inner,
                target,
                exclusive,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                idempotency_key,
            )
            .await
    }

    async fn create_demand(
        &self,
        target: ResolvedTarget,
        method_name: &str,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
    ) -> Result<Box<dyn RpcDemand>, RpcError> {
        self.decorator
            .create_demand(
                &*self.inner,
                target,
                method_name,
                invocation,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                idempotency_key,
                freshness_disposition,
            )
            .await
    }

    async fn invoke_and_await(
        &self,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        scope_card: Option<ScopeCard>,
        awaited_rpc_proof: Option<AwaitedRpcProof>,
    ) -> Result<SchemaValue, RpcError> {
        self.decorator
            .invoke_and_await(
                &*self.inner,
                target,
                idempotency_key,
                freshness_disposition,
                expected_callee_fingerprint,
                method_name,
                method_parameters,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                scope_card,
                awaited_rpc_proof,
            )
            .await
    }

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
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        scope_card: Option<ScopeCard>,
        awaited_rpc_proof: Option<AwaitedRpcProof>,
    ) -> Result<DurableRpcInvocationResult, RpcError> {
        self.decorator
            .invoke_and_await_streaming(
                &*self.inner,
                target,
                idempotency_key,
                method_name,
                method_parameters,
                input_mappings,
                expected_callee_fingerprint,
                attempt_id,
                origin_invocation,
                accepted_inputs,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                scope_card,
                awaited_rpc_proof,
            )
            .await
    }

    async fn invoke(
        &self,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
    ) -> Result<(), RpcError> {
        self.decorator
            .invoke(
                &*self.inner,
                target,
                idempotency_key,
                freshness_disposition,
                expected_callee_fingerprint,
                method_name,
                method_parameters,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
            )
            .await
    }
}
