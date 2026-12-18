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

use crate::durable_host::durable_session::StreamSession;
use crate::durable_host::durable_stream::SessionError;
use crate::services::oplog::CommitLevel;
use crate::services::oplog::TEST_READ;
use crate::services::rpc::Rpc;
use crate::services::rpc::RpcDemand;
use crate::worker::target::ResolvedTarget;
use golem_common::model::AgentId;
use golem_common::model::IdempotencyKey;
use golem_common::model::InvocationRequestKey;
use golem_common::model::OwnedAgentId;
use golem_common::model::account::AccountId;
use golem_common::model::agent::AgentConfigEntryDto;
use golem_common::model::agent::InvocationFreshnessDisposition;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::caller::Caller;
use golem_common::model::card::ScopeCard;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::invocation_context::SpanId;
use golem_common::model::oplog::DurableFunctionType;
use golem_common::model::oplog::HostPayloadPair;
use golem_common::model::oplog::host_functions::GolemRpcWasmRpcUpsert;
use golem_common::schema::schema_value::SchemaValue;
use golem_schema::schema::wit::PermissionCardHandleDropper;
use golem_schema::schema::wit::PermissionCardHandleRep;
use golem_schema::schema::wit::QuotaTokenHandleDropper;
use golem_schema::schema::wit::SecretHandleDropper;
use golem_schema::schema::wit::wire as core_wire;
use std::sync::Arc;
use std::time::Duration;
use wasmtime::component::Resource;

use super::*;
use crate::services::rpc::RpcError as ServiceRpcError;
use async_trait::async_trait;
use golem_common::data_value;
use golem_common::model::card::CardId;
use golem_common::model::component::ComponentId;
use golem_schema::schema::wit::{QuotaTokenHandleRep, SecretHandleRep};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use test_r::test;
use uuid::Uuid;
use wasmtime::component::ResourceTable;

/// An accepted streaming RPC that leaves a caller-owned input unbound cancels that input. When
/// the commit of the cancellation meets an oplog whose storage did not answer, the caller
/// keeps the unreadable oplog and traps for recovery instead of receiving an RPC failure.
#[test]
#[test_r::timeout("30s")]
async fn an_unreadable_oplog_while_cancelling_unbound_inputs_traps_for_recovery() {
    use crate::durable_host::durable_stream::tests::{TestOplog, identity, registration};
    use crate::durable_host::durable_stream::{DurableStreamCommit, DurableStreamStore};
    use crate::services::oplog::{
        Oplog, OplogReadError, OplogReadSource, OplogRefusal, UnreadableOplog,
    };
    use golem_common::base_model::durable_stream::{
        SessionStreamRole, StreamBindingRecord, StreamRegistrationCoordinate,
        StreamRegistrationInvocation, StreamRootKind, StreamSessionMappingRecord, StreamSourceKind,
        StreamValuePathStep,
    };
    use golem_service_base::error::worker_executor::WorkerExecutorError;

    let identity = identity();
    let oplog = Arc::new(TestOplog::default());
    let refusal = Arc::new(Mutex::new(None::<UnreadableOplog>));
    let commit: DurableStreamCommit = Arc::new({
        let oplog = oplog.clone();
        let refusal = refusal.clone();
        move |committed| {
            let oplog = oplog.clone();
            let refusal = refusal.lock().unwrap().clone();
            Box::pin(async move {
                let result = match refusal {
                    Some(unreadable) => Err(OplogRefusal::Unreadable(unreadable)),
                    None => {
                        oplog
                            .commit(CommitLevel::Always)
                            .await
                            .expect("oplog write");
                        Ok(())
                    }
                };
                if let Some(committed) = committed {
                    let _ = committed.send(result);
                }
            })
        }
    });
    let producer = DurableStreamStore::load_with_commit(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
        commit,
    )
    .await
    .unwrap();
    let handle = producer
        .register(
            None,
            registration(
                &identity,
                StreamRegistrationCoordinate::Root {
                    invocation_id: identity.invocation.clone(),
                    root_kind: StreamRootKind::MethodInput,
                    recursive_value_path: vec![StreamValuePathStep::TupleElement(0)],
                },
                StreamSourceKind::AgentHostedInput,
            ),
        )
        .await
        .unwrap()
        .value;
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 0,
        handle,
        role: SessionStreamRole::Input,
    };
    let binding: StreamBindingRecord = producer
        .local_binding(mapping.transport_stream_id, &mapping.handle, mapping.role)
        .await
        .unwrap();
    let streams = StreamSession::open(
        producer.clone(),
        oplog.clone(),
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        vec![binding],
    )
    .await
    .unwrap();
    let unreadable = UnreadableOplog::new(
        &identity.agent_id,
        OplogReadError::source_unavailable(OplogReadSource::Archive(1), "outage"),
    );
    *refusal.lock().unwrap() = Some(unreadable.clone());
    let (accepted, acceptance) = tokio::sync::oneshot::channel();
    accepted
        .send(golem_api_grpc::proto::golem::worker::InvocationAccepted::default())
        .unwrap();

    let result = await_streaming_rpc_acceptance(
        &streams,
        None,
        acceptance,
        std::future::pending::<
            Result<crate::services::rpc::DurableRpcInvocationResult, ServiceRpcError>,
        >(),
    )
    .await;

    let error = match result {
        Err(SessionError::Unreadable(error)) => error,
        Err(other) => panic!("expected the unreadable oplog of the caller, got {other}"),
        Ok(_) => panic!("expected the unreadable oplog of the caller, got an RPC result"),
    };
    assert_eq!(error, unreadable);
    let trap = SessionError::Unreadable(error).into_trap();
    assert!(
        matches!(
            trap.downcast_ref::<WorkerExecutorError>(),
            Some(WorkerExecutorError::RecoveryRequired { .. })
        ),
        "a transient unreadable oplog must trap for recovery, got {trap:?}"
    );
}

#[test]
async fn dropping_rpc_task_revokes_wait_before_task_cleanup() {
    use crate::worker::suspension::OwnerSuspension;
    use crate::worker::suspension::tests::{blocked_timer, eligible_now};
    use std::future::{Future, pending};
    use std::task::Context;
    use std::time::Instant;

    let owner = OwnerSuspension::new();
    let (store, _, _timer) = blocked_timer(&owner, Instant::now() + Duration::from_secs(30));
    let activity = store.rpc_activity(Duration::ZERO, Duration::from_secs(5), None);
    let revoker = activity.revoker();
    let remote = revoker.clone();
    // Retain the coordinated future independently to delay background task cleanup.
    let mut delayed_cleanup = Box::pin(
        activity
            .coordinate(async move { remote.remote_wait(pending::<anyhow::Result<()>>()).await }),
    );
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(delayed_cleanup.as_mut().poll(&mut cx).is_pending());
    assert!(eligible_now(&owner));
    let task = RpcTask {
        task: wasmtime_wasi::runtime::spawn(pending()),
        revoker: Some(revoker),
    };

    drop(task);
    assert!(!eligible_now(&owner));
    assert!(delayed_cleanup.as_mut().poll(&mut cx).is_pending());
    assert!(!eligible_now(&owner));
    drop(delayed_cleanup);
    assert!(eligible_now(&owner));
}

#[test]
fn logical_ephemeral_rpc_connection_creation_is_local_durability() {
    use crate::durable_host::durability::{DurableExecutionState, InFunctionRetryController};

    for (activates_target, function_type) in [
        (false, DurableFunctionType::WriteLocal),
        (true, DurableFunctionType::WriteRemote),
    ] {
        assert_eq!(
            rpc_connection_function_type(activates_target),
            function_type
        );
        let retry = InFunctionRetryController::new(
            rpc_connection_function_type(activates_target),
            DurableExecutionState {
                is_live: false,
                snapshotting_mode: false,
                max_in_function_retry_delay: Duration::ZERO,
                durable_wait: false,
            },
            GolemRpcWasmRpcUpsert::FQFN,
        );
        assert!(retry.can_reexecute_on_incomplete_replay());
    }
}

#[test]
fn embedded_rpc_span_uses_parent_within_trace_and_link_across_traces() {
    let trace_a = golem_common::model::invocation_context::TraceId::generate();
    let trace_b = golem_common::model::invocation_context::TraceId::generate();
    let current = SpanId::generate();
    let connection = SpanId::generate();
    let key = IdempotencyKey::new("rpc-key".to_string());

    let same_trace = embedded_invocation_span_started(
        &trace_a,
        &["a=1".to_string()],
        &current,
        &connection,
        (trace_a.clone(), vec!["a=1".to_string()]),
        "same",
        &key,
    );
    assert_eq!(same_trace.parent_span_id, Some(connection.clone()));
    assert!(same_trace.links.is_empty());

    let cross_trace = embedded_invocation_span_started(
        &trace_b,
        &["b=2".to_string()],
        &current,
        &connection,
        (trace_a.clone(), vec!["a=1".to_string()]),
        "cross",
        &key,
    );
    assert_eq!(cross_trace.parent_span_id, Some(current));
    assert_eq!(cross_trace.links.len(), 1);
    assert_eq!(cross_trace.links[0].trace_id, trace_a);
    assert_eq!(cross_trace.links[0].span_id, connection);
    assert_eq!(cross_trace.links[0].trace_states, vec!["a=1".to_string()]);
}

struct FixedDemand {
    fingerprint: AgentFingerprint,
}

impl RpcDemand for FixedDemand {
    fn fingerprint(&self) -> AgentFingerprint {
        self.fingerprint
    }
}

struct ActivatingRpc {
    live_fingerprint: AgentFingerprint,
    create_called: AtomicBool,
    invoke_called: AtomicBool,
    dispatched_fingerprint: Mutex<Option<AgentFingerprint>>,
}

struct RecordingScopeCardRpc {
    fingerprint: AgentFingerprint,
    dispatched_scope_card: Mutex<Option<ScopeCard>>,
}

struct TableCapabilityDropper {
    table: ResourceTable,
}

impl QuotaTokenHandleDropper for TableCapabilityDropper {
    fn drop_quota_token_handle(&mut self, handle: Resource<QuotaTokenHandleRep>) {
        let _ = self.table.delete(handle);
    }
}

impl SecretHandleDropper for TableCapabilityDropper {
    fn drop_secret_handle(&mut self, handle: Resource<SecretHandleRep>) {
        let _ = self.table.delete(handle);
    }
}

impl PermissionCardHandleDropper for TableCapabilityDropper {
    fn drop_permission_card_handle(&mut self, handle: Resource<PermissionCardHandleRep>) {
        let _ = self.table.delete(handle);
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl Rpc for ActivatingRpc {
    async fn wake_waiter(
        &self,
        _waiter: &crate::services::rpc_waiters::RpcWaiter,
    ) -> Result<(), golem_service_base::error::worker_executor::WorkerExecutorError> {
        Ok(())
    }

    async fn relay_awaited_rpc(
        &self,
        _: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result,
        WorkerExecutorError,
    > {
        unreachable!("test only exercises invoke-and-await dispatch")
    }

    async fn invocation_handle(
        &self,
        _invocation_id: &golem_common::model::OwnedInvocationId,
        _caller: &golem_common::model::caller::Caller,
        _ancestors: &golem_common::base_model::InvocationAncestors,
        _operation: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation,
        _auth: &AuthCtx,
        _known_contracts: &[[u8; 32]],
    ) -> Result<
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess,
        WorkerExecutorError,
    > {
        unreachable!("test only exercises invoke-and-await dispatch")
    }

    async fn create_and_initialize(
        &self,
        _target: ResolvedTarget,
        _exclusive: bool,
        _self_created_by: AccountId,
        _self_agent_id: &AgentId,
        _self_env: &[(String, String)],
        _self_stack: InvocationContextStack,
        _caller: &Caller,
        _ancestors: &golem_common::base_model::InvocationAncestors,
        _parent_invocation: &golem_common::base_model::ParentInvocation,
        _config: Vec<AgentConfigEntryDto>,
        _auth_ctx: &AuthCtx,
        _idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, WorkerExecutorError> {
        self.create_called.store(true, Ordering::SeqCst);
        Ok(Box::new(FixedDemand {
            fingerprint: self.live_fingerprint,
        }))
    }

    async fn schedule_invocation(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _expected_fingerprint: AgentFingerprint,
        _request_key: InvocationRequestKey,
        _invocation: golem_common::model::AgentInvocation,
        _scheduled_at: jiff::Timestamp,
        _self_agent_id: &golem_common::model::AgentId,
        _auth_ctx: &AuthCtx,
    ) -> Result<(), ServiceRpcError> {
        Err(ServiceRpcError::ProtocolError {
            details: "scheduling is not supported by this test RPC".to_string(),
        })
    }

    async fn create_demand(
        &self,
        _target: ResolvedTarget,
        _method_name: &str,
        _invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
        _self_created_by: AccountId,
        _self_agent_id: &AgentId,
        _self_env: &[(String, String)],
        _self_stack: InvocationContextStack,
        _caller: &Caller,
        _ancestors: &golem_common::base_model::InvocationAncestors,
        _parent_invocation: &golem_common::base_model::ParentInvocation,
        _config: Vec<AgentConfigEntryDto>,
        _auth_ctx: &AuthCtx,
        _idempotency_key: Option<IdempotencyKey>,
        _freshness_disposition: golem_common::model::agent::InvocationFreshnessDisposition,
    ) -> Result<Box<dyn RpcDemand>, ServiceRpcError> {
        self.create_called.store(true, Ordering::SeqCst);
        Ok(Box::new(FixedDemand {
            fingerprint: self.live_fingerprint,
        }))
    }

    async fn invoke_and_await(
        &self,
        _target: ResolvedTarget,
        _idempotency_key: Option<IdempotencyKey>,
        _freshness_disposition: golem_common::model::agent::InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<golem_common::model::AgentFingerprint>,
        _method_name: String,
        _method_parameters: SchemaValue,
        _self_created_by: AccountId,
        _self_agent_id: &AgentId,
        _self_env: &[(String, String)],
        _self_stack: InvocationContextStack,
        _caller: &Caller,
        _ancestors: &golem_common::base_model::InvocationAncestors,
        _parent_invocation: &golem_common::base_model::ParentInvocation,
        _config: Vec<AgentConfigEntryDto>,
        _auth_ctx: &AuthCtx,
        _scope_card: Option<ScopeCard>,
        _awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<SchemaValue, ServiceRpcError> {
        *self.dispatched_fingerprint.lock().unwrap() = expected_callee_fingerprint;
        self.invoke_called.store(true, Ordering::SeqCst);
        Ok(SchemaValue::Tuple { elements: vec![] })
    }

    async fn invoke(
        &self,
        _target: ResolvedTarget,
        _idempotency_key: Option<IdempotencyKey>,
        _freshness_disposition: golem_common::model::agent::InvocationFreshnessDisposition,
        _expected_callee_fingerprint: Option<golem_common::model::AgentFingerprint>,
        _method_name: String,
        _method_parameters: SchemaValue,
        _self_created_by: AccountId,
        _self_agent_id: &AgentId,
        _self_env: &[(String, String)],
        _self_stack: InvocationContextStack,
        _caller: &Caller,
        _ancestors: &golem_common::base_model::InvocationAncestors,
        _parent_invocation: &golem_common::base_model::ParentInvocation,
        _config: Vec<AgentConfigEntryDto>,
        _auth_ctx: &AuthCtx,
    ) -> Result<(), ServiceRpcError> {
        unreachable!("test only exercises invoke-and-await dispatch")
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl Rpc for RecordingScopeCardRpc {
    async fn wake_waiter(
        &self,
        _waiter: &crate::services::rpc_waiters::RpcWaiter,
    ) -> Result<(), golem_service_base::error::worker_executor::WorkerExecutorError> {
        Ok(())
    }

    async fn relay_awaited_rpc(
        &self,
        _: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result,
        WorkerExecutorError,
    > {
        unreachable!("test only exercises invoke-and-await dispatch")
    }

    async fn invocation_handle(
        &self,
        _invocation_id: &golem_common::model::OwnedInvocationId,
        _caller: &golem_common::model::caller::Caller,
        _ancestors: &golem_common::base_model::InvocationAncestors,
        _operation: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation,
        _auth: &AuthCtx,
        _known_contracts: &[[u8; 32]],
    ) -> Result<
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess,
        WorkerExecutorError,
    > {
        unreachable!("test only exercises invoke-and-await dispatch")
    }

    async fn create_and_initialize(
        &self,
        _target: ResolvedTarget,
        _exclusive: bool,
        _self_created_by: AccountId,
        _self_agent_id: &AgentId,
        _self_env: &[(String, String)],
        _self_stack: InvocationContextStack,
        _caller: &Caller,
        _ancestors: &golem_common::base_model::InvocationAncestors,
        _parent_invocation: &golem_common::base_model::ParentInvocation,
        _config: Vec<AgentConfigEntryDto>,
        _auth_ctx: &AuthCtx,
        _idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, WorkerExecutorError> {
        Ok(Box::new(FixedDemand {
            fingerprint: self.fingerprint,
        }))
    }

    async fn schedule_invocation(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _expected_fingerprint: AgentFingerprint,
        _request_key: InvocationRequestKey,
        _invocation: golem_common::model::AgentInvocation,
        _scheduled_at: jiff::Timestamp,
        _self_agent_id: &golem_common::model::AgentId,
        _auth_ctx: &AuthCtx,
    ) -> Result<(), ServiceRpcError> {
        Err(ServiceRpcError::ProtocolError {
            details: "scheduling is not supported by this test RPC".to_string(),
        })
    }

    async fn create_demand(
        &self,
        _target: ResolvedTarget,
        _method_name: &str,
        _invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
        _self_created_by: AccountId,
        _self_agent_id: &AgentId,
        _self_env: &[(String, String)],
        _self_stack: InvocationContextStack,
        _caller: &Caller,
        _ancestors: &golem_common::base_model::InvocationAncestors,
        _parent_invocation: &golem_common::base_model::ParentInvocation,
        _config: Vec<AgentConfigEntryDto>,
        _auth_ctx: &AuthCtx,
        _idempotency_key: Option<IdempotencyKey>,
        _freshness_disposition: golem_common::model::agent::InvocationFreshnessDisposition,
    ) -> Result<Box<dyn RpcDemand>, ServiceRpcError> {
        Ok(Box::new(FixedDemand {
            fingerprint: self.fingerprint,
        }))
    }

    async fn invoke_and_await(
        &self,
        _target: ResolvedTarget,
        _idempotency_key: Option<IdempotencyKey>,
        _freshness_disposition: golem_common::model::agent::InvocationFreshnessDisposition,
        _expected_callee_fingerprint: Option<golem_common::model::AgentFingerprint>,
        _method_name: String,
        _method_parameters: SchemaValue,
        _self_created_by: AccountId,
        _self_agent_id: &AgentId,
        _self_env: &[(String, String)],
        _self_stack: InvocationContextStack,
        _caller: &Caller,
        _ancestors: &golem_common::base_model::InvocationAncestors,
        _parent_invocation: &golem_common::base_model::ParentInvocation,
        _config: Vec<AgentConfigEntryDto>,
        _auth_ctx: &AuthCtx,
        scope_card: Option<ScopeCard>,
        _awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<SchemaValue, ServiceRpcError> {
        *self.dispatched_scope_card.lock().unwrap() = scope_card;
        Ok(SchemaValue::Tuple { elements: vec![] })
    }

    async fn invoke(
        &self,
        _target: ResolvedTarget,
        _idempotency_key: Option<IdempotencyKey>,
        _freshness_disposition: golem_common::model::agent::InvocationFreshnessDisposition,
        _expected_callee_fingerprint: Option<golem_common::model::AgentFingerprint>,
        _method_name: String,
        _method_parameters: SchemaValue,
        _self_created_by: AccountId,
        _self_agent_id: &AgentId,
        _self_env: &[(String, String)],
        _self_stack: InvocationContextStack,
        _caller: &Caller,
        _ancestors: &golem_common::base_model::InvocationAncestors,
        _parent_invocation: &golem_common::base_model::ParentInvocation,
        _config: Vec<AgentConfigEntryDto>,
        _auth_ctx: &AuthCtx,
    ) -> Result<(), ServiceRpcError> {
        unreachable!("test only exercises invoke-and-await dispatch")
    }
}

fn agent_id(h: u128) -> AgentId {
    AgentId::from_parts(7, h)
}

#[test]
async fn replay_pending_activation_makes_no_create_request() {
    let persisted_fingerprint = AgentFingerprint(Uuid::from_u128(10));
    let rpc = Arc::new(ActivatingRpc {
        live_fingerprint: AgentFingerprint(Uuid::from_u128(11)),
        create_called: AtomicBool::new(false),
        invoke_called: AtomicBool::new(false),
        dispatched_fingerprint: Mutex::new(None),
    });

    let result = spawn_rpc_task_with_retry::<crate::workerctx::default::Context>(
        None,
        rpc.clone(),
        ResolvedTarget::existing(OwnedAgentId::new(EnvironmentId::new(), &agent_id(4))),
        IdempotencyKey::new("replay-pending-activation".to_string()),
        "run".to_string(),
        SchemaValue::Tuple { elements: vec![] },
        AccountId::new(),
        agent_id(5),
        crate::test_callers::agent_caller(agent_id(5)),
        Default::default(),
        golem_common::base_model::ParentInvocation::AgentWork(
            golem_common::model::AgentId::from_parts(1, 1),
        ),
        vec![],
        vec![],
        InvocationContextStack::fresh(),
        None,
        AuthCtx::system(),
        Some(RpcTargetActivation {
            target_fingerprint: persisted_fingerprint,
            env: vec![],
            config: vec![],
        }),
        None,
        InvocationFreshnessDisposition::MayExist,
        None,
        None,
    )
    .await;

    result.unwrap().unwrap();
    assert!(
        !rpc.create_called.load(Ordering::SeqCst),
        "a recorded activation must not create its target again"
    );
    assert!(rpc.invoke_called.load(Ordering::SeqCst));
    assert_eq!(
        *rpc.dispatched_fingerprint.lock().unwrap(),
        Some(persisted_fingerprint),
        "the call must be pinned to the recorded incarnation"
    );
}

#[test]
async fn await_dispatch_forwards_the_resolved_scope_card_to_the_rpc_layer() {
    let scope_card = ScopeCard {
        scope_card_id: CardId(Uuid::from_u128(20)),
        root_card_ids: vec![CardId(Uuid::from_u128(10))],
        lower_positive: vec![],
        lower_negative: vec![],
        upper_positive: vec![],
        upper_negative: vec![],
        expires_at: None,
    };
    let rpc = Arc::new(RecordingScopeCardRpc {
        fingerprint: AgentFingerprint(Uuid::from_u128(30)),
        dispatched_scope_card: Mutex::new(None),
    });

    let result = spawn_rpc_task_with_retry::<crate::workerctx::default::Context>(
        None,
        rpc.clone(),
        ResolvedTarget::existing(OwnedAgentId::new(EnvironmentId::new(), &agent_id(4))),
        IdempotencyKey::new("scope-card-dispatch".to_string()),
        "run".to_string(),
        SchemaValue::Tuple { elements: vec![] },
        AccountId::new(),
        agent_id(5),
        crate::test_callers::agent_caller(agent_id(5)),
        Default::default(),
        golem_common::base_model::ParentInvocation::AgentWork(
            golem_common::model::AgentId::from_parts(1, 1),
        ),
        vec![],
        vec![],
        InvocationContextStack::fresh(),
        None,
        AuthCtx::system(),
        None,
        None,
        InvocationFreshnessDisposition::MayExist,
        Some(scope_card.clone()),
        None,
    )
    .await;

    result
        .expect("dispatch should not fail at the host layer")
        .expect("RPC invocation should succeed");
    assert_eq!(*rpc.dispatched_scope_card.lock().unwrap(), Some(scope_card));
}

#[test]
fn rejected_rpc_creation_drains_every_config_handle() {
    let mut dropper = TableCapabilityDropper {
        table: ResourceTable::new(),
    };
    let first = dropper
        .table
        .push(QuotaTokenHandleRep::new(()))
        .expect("first config quota token should be inserted");
    let second = dropper
        .table
        .push(QuotaTokenHandleRep::new(()))
        .expect("second config quota token should be inserted");
    let first_rep = first.rep();
    let second_rep = second.rep();
    let config = [first, second]
        .into_iter()
        .enumerate()
        .map(|(index, handle)| {
            golem_component_host::bindings::golem::agent::common::TypedAgentConfigValue {
                path: vec![format!("config-{index}")],
                value: core_wire::TypedSchemaValue {
                    graph: core_wire::SchemaGraph {
                        type_nodes: vec![],
                        defs: vec![],
                        root: 0,
                    },
                    value: core_wire::SchemaValueTree {
                        value_nodes: vec![core_wire::SchemaValueNode::QuotaTokenHandle(handle)],
                        root: 0,
                    },
                },
            }
        })
        .collect();

    discard_owned_rpc_config(config, &mut dropper);

    assert!(
        dropper
            .table
            .get(&Resource::<QuotaTokenHandleRep>::new_borrow(first_rep))
            .is_err()
    );
    assert!(
        dropper
            .table
            .get(&Resource::<QuotaTokenHandleRep>::new_borrow(second_rep))
            .is_err()
    );
}

#[test]
fn ephemeral_invocation_target_is_derived_from_the_host_call_key() {
    let environment_id = EnvironmentId::new();
    let component_id = ComponentId(Uuid::from_u128(1));
    let type_id = golem_common::model::type_id::TypeId::try_from(7u32).unwrap();
    let constructor = ParsedAgentKey::try_new(
        golem_common::model::agent::AgentTypeName("ephemeral-target".to_string()),
        data_value!("constructor"),
    )
    .unwrap();
    let ephemeral = EphemeralRpcTarget {
        type_id,
        component_id,
        constructor,
    };
    let logical_owned_agent = OwnedAgentId::new(environment_id, &agent_id(6));
    let first_key = IdempotencyKey::new("first-call".to_string());

    let first =
        invocation_target_agent_id(&logical_owned_agent, Some(&ephemeral), &first_key, "run")
            .unwrap();
    let first_retry = invocation_target_agent_id(
        &logical_owned_agent,
        Some(&ephemeral),
        &IdempotencyKey::new("first-call".to_string()),
        "run",
    )
    .unwrap();
    let second = invocation_target_agent_id(
        &logical_owned_agent,
        Some(&ephemeral),
        &IdempotencyKey::new("second-call".to_string()),
        "run",
    )
    .unwrap();

    assert_eq!(first, first_retry);
    assert_ne!(first, second);
    assert_eq!(first.environment_id, environment_id);
    assert_eq!(first.agent_id().type_id(), Some(type_id));
    assert_eq!(
        first.agent_id(),
        AgentId::ephemeral_invocation(
            environment_id,
            type_id,
            &InvocationRequestKey::Internal(first_key.clone()).owner_key("run"),
        )
    );
    assert_ne!(
        first,
        invocation_target_agent_id(&logical_owned_agent, Some(&ephemeral), &first_key, "other")
            .unwrap()
    );
    let invocation_id = InvocationRequestKey::Internal(first_key.clone()).finalize(
        first.agent_id(),
        AgentFingerprint(Uuid::from_u128(42)),
        "run",
    );
    let metadata = invocation_metadata(&invocation_id).unwrap();
    assert_eq!(
        golem_component_host::agent::decode_agent_id(metadata.agent_id),
        first.agent_id()
    );
    let golem_schema::schema::wit::wire::InvocationOwner::Agent(owner) =
        metadata.invocation_id.owner
    else {
        panic!("RPC invocation metadata must name the target agent as the owner");
    };
    assert_eq!(
        golem_component_host::agent::decode_agent_id(owner),
        first.agent_id()
    );
    let id = Uuid::from(metadata.invocation_id.id);
    assert_eq!(id, invocation_id.uuid());
    assert_ne!(id.to_string(), first_key.value);
}

#[test]
fn final_rpc_metadata_uses_recorded_preparation_and_accepted_invocation() {
    use golem_common::model::oplog::{
        HostResponseGolemRpcInvocationAccepted, HostResponseGolemRpcPrepareInvocation,
    };

    let target = agent_id(6);
    let key = InvocationRequestKey::Internal(IdempotencyKey::from("child"));
    let preparation = HostResponseGolemRpcPrepareInvocation {
        result: Ok(AgentFingerprint(Uuid::from_u128(42))),
    };
    let bytes = desert_rust::serialize_to_byte_vec(&preparation).unwrap();
    let replayed: HostResponseGolemRpcPrepareInvocation = desert_rust::deserialize(&bytes).unwrap();
    let final_id = key.finalize(target, preparation.result.unwrap(), "run");
    let replayed_id = key.finalize(target, replayed.result.unwrap(), "run");
    assert_eq!(
        Uuid::from(invocation_metadata(&final_id).unwrap().invocation_id.id),
        Uuid::from(invocation_metadata(&replayed_id).unwrap().invocation_id.id)
    );
    assert_ne!(
        final_id,
        key.finalize(target, AgentFingerprint(Uuid::from_u128(43)), "run")
    );

    let accepted = HostResponseGolemRpcInvocationAccepted {
        result: Ok(final_id.clone()),
    };
    let bytes = desert_rust::serialize_to_byte_vec(&accepted).unwrap();
    let replayed: HostResponseGolemRpcInvocationAccepted =
        desert_rust::deserialize(&bytes).unwrap();
    let replayed_id = replayed.result.unwrap();
    assert_eq!(replayed_id, final_id);
    assert_eq!(
        Uuid::from(super::invocation::wire_invocation_id(&replayed_id).id),
        final_id.uuid()
    );
    let tool_target = OwnedInvocationId::new(
        golem_common::model::InvocationOwner::Tool(
            golem_common::model::tool::ToolName::try_from("streaming").unwrap(),
        ),
        final_id.id(),
    );
    assert!(invocation_metadata(&tool_target).is_err());
}

#[test]
fn only_the_first_sender_dispatch_can_be_known_fresh() {
    let first_dispatch = AtomicBool::new(true);

    assert_eq!(
        take_dispatch_freshness(&first_dispatch),
        InvocationFreshnessDisposition::KnownFresh
    );
    assert_eq!(
        take_dispatch_freshness(&first_dispatch),
        InvocationFreshnessDisposition::MayExist
    );
}

#[test]
fn known_fresh_requires_live_execution_and_an_ephemeral_target() {
    assert!(known_fresh_dispatch_allowed(true, true));
    assert!(!known_fresh_dispatch_allowed(true, false));
    assert!(!known_fresh_dispatch_allowed(false, true));
    assert!(!known_fresh_dispatch_allowed(false, false));
}

#[test]
fn deferred_ephemeral_target_never_requests_replay_activation() {
    let target = WasmRpcTargetActivation::DeferredEphemeral {
        env: vec![("KEY".to_string(), "value".to_string())],
        config: vec![],
    };

    assert!(target.deferred_activation().is_none());
    assert_eq!(
        target.target_creation_data().0,
        vec![("KEY".to_string(), "value".to_string())]
    );
}

/// A reentrant call never runs however often it is sent, so it is the call's permanent result; a
/// full pending bound drains, so the caller retries it with the same key, no sooner than the
/// target's `Retry-After`.
#[test]
fn reentrant_call_is_permanent_and_a_full_pending_bound_is_transient() {
    use super::execution::{classify_rpc_error, rpc_retry_floor};
    use crate::durable_host::durability::HostFailureKind;
    use crate::services::rpc::RpcError;
    use golem_service_base::error::worker_executor::WorkerExecutorError;

    let agent_id = AgentId::from_parts(7, 3);
    assert_eq!(
        classify_rpc_error(&RpcError::from(WorkerExecutorError::reentrant_call(
            &agent_id
        ))),
        HostFailureKind::Permanent
    );
    assert_eq!(
        classify_rpc_error(&RpcError::from(WorkerExecutorError::PendingBoundFull {
            agent_id,
            retry_after_seconds: 1,
        })),
        HostFailureKind::Transient
    );
    assert_eq!(
        rpc_retry_floor(&RpcError::from(WorkerExecutorError::PendingBoundFull {
            agent_id,
            retry_after_seconds: 3,
        })),
        std::time::Duration::from_secs(3)
    );
    assert_eq!(
        rpc_retry_floor(&RpcError::RemoteInternalError {
            details: "unavailable".to_string(),
        }),
        std::time::Duration::ZERO,
        "other transient failures keep the policy's delay"
    );
}

/// A full pending bound is the only RPC failure with `status-code` 429 and `error-kind`
/// `pending-bound-full`, so a user policy that selects either one, such as an unbounded retry,
/// applies to the back pressure of the target and not to other transient failures.
#[test]
fn a_retry_policy_can_select_a_full_pending_bound() {
    use super::execution::add_rpc_error_retry_properties;
    use crate::services::rpc::RpcError;
    use golem_common::model::RetryConfig;
    use golem_common::model::{NamedRetryPolicy, Predicate, PredicateValue, RetryContext};
    use golem_common::model::{RetryPolicy, RetryProperties};
    use golem_service_base::error::worker_executor::WorkerExecutorError;

    let base = RetryContext::rpc(
        "invoke-and-await",
        &OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 3)),
        ComponentId(Uuid::from_u128(1)),
        &golem_common::model::agent::AgentTypeName("target".to_string()),
        "route",
    );
    let properties_of = |error: &RpcError| {
        let mut properties: RetryProperties = base.clone();
        properties.set("error-type", PredicateValue::Text("transient".to_string()));
        add_rpc_error_retry_properties(error, &mut properties);
        properties
    };
    let full = properties_of(&RpcError::from(WorkerExecutorError::PendingBoundFull {
        agent_id: AgentId::from_parts(7, 3),
        retry_after_seconds: 1,
    }));
    let unavailable = properties_of(&RpcError::RemoteInternalError {
        details: "unavailable".to_string(),
    });

    let unbounded = |name: &str, predicate: Predicate| NamedRetryPolicy {
        name: name.to_string(),
        priority: 10,
        predicate,
        policy: RetryPolicy::Periodic(std::time::Duration::from_secs(1)),
    };
    for user_policy in [
        unbounded(
            "by-error-kind",
            Predicate::PropEq {
                property: "error-kind".to_string(),
                value: PredicateValue::Text("pending-bound-full".to_string()),
            },
        ),
        unbounded(
            "by-status-code",
            Predicate::PropIn {
                property: "status-code".to_string(),
                values: vec![PredicateValue::Integer(429), PredicateValue::Integer(503)],
            },
        ),
    ] {
        let policies = vec![
            NamedRetryPolicy::default_from_config(&RetryConfig::max_attempts_3()),
            user_policy.clone(),
        ];
        let selected = |properties: &RetryProperties| {
            NamedRetryPolicy::resolve(&policies, properties)
                .unwrap()
                .map(|policy| policy.name.clone())
        };
        assert_eq!(selected(&full), Some(user_policy.name.clone()));
        assert!(!user_policy.policy.is_bounded());
        assert_eq!(
            selected(&unavailable),
            Some("default".to_string()),
            "{}: other transient failures keep the default policy",
            user_policy.name
        );
    }
}

#[test]
#[test_r::timeout("15s")]
async fn cancelling_a_returned_binding_keeps_ownership_with_the_guest() -> anyhow::Result<()> {
    use crate::durable_host::concurrent::{
        DropEvent, InMemoryOplog, MarkerReceipt, await_marker_receipt, live_delivery_token,
    };
    use crate::services::oplog::Oplog;
    use golem_common::model::OplogIndex;
    use golem_common::model::oplog::OplogEntry;
    use std::sync::atomic::AtomicUsize;
    use wasmtime::component::{Component, Linker, ResourceType};

    struct State {
        table: ResourceTable,
        constructed: bool,
        cleanup: tokio::sync::mpsc::UnboundedReceiver<DropEvent>,
        markers: Vec<MarkerReceipt>,
        pool: Arc<tokio::sync::Semaphore>,
        first_rep: Option<u32>,
        drops: usize,
    }

    fn drain(state: &mut State) -> anyhow::Result<()> {
        while let Ok(event) = state.cleanup.try_recv() {
            match event {
                DropEvent::AwaitCompletionMarker {
                    receipt: Some(receipt),
                    ..
                } => {
                    state.markers.push(receipt);
                }
                DropEvent::DiscardRpcBinding { cleanup } => {
                    if let Some(rep) = cleanup.rep {
                        drop(
                            state.table.delete(
                                Resource::<tokio::sync::OwnedSemaphorePermit>::new_own(rep),
                            )?,
                        );
                    }
                }
                event => anyhow::bail!("unexpected cleanup: {event:?}"),
            }
        }
        Ok(())
    }

    let mut config = wasmtime::Config::new();
    config.concurrency_support(true);
    let engine = wasmtime::Engine::new(&config)?;
    let component = Component::new(
        &engine,
        r#"(component
            (import "connection" (type $connection (sub resource)))
            (import "connect" (func $connect async (result (own $connection))))
            (import "constructed" (func $constructed (result bool)))
            (import "drain" (func $drain))
            (import "replacement" (func $replacement (result (own $connection))))
            (core module $memory (memory (export "memory") 1))
            (core instance $memory (instantiate $memory))
            (core module $guest
                (import "" "memory" (memory 1))
                (import "" "connect" (func $connect (param i32) (result i32)))
                (import "" "constructed" (func $constructed (result i32)))
                (import "" "drain" (func $drain))
                (import "" "replacement" (func $replacement (result i32)))
                (import "" "cancel" (func $cancel (param i32) (result i32)))
                (import "" "subtask-drop" (func $subtask-drop (param i32)))
                (import "" "resource-drop" (func $resource-drop (param i32)))
                (import "" "yield" (func $yield (result i32)))
                (func (export "run") (param $delayed i32) (local $task i32)
                    (local.set $task (call $connect (i32.const 0)))
                    (if (i32.ne (i32.and (local.get $task) (i32.const 15)) (i32.const 1))
                        (then unreachable))
                    (local.set $task (i32.shr_u (local.get $task) (i32.const 4)))
                    (block $ready (loop $wait
                        (br_if $ready (call $constructed))
                        (drop (call $yield))
                        (br $wait)))
                    (if (i32.ne (call $cancel (local.get $task)) (i32.const 2))
                        (then unreachable))
                    (call $subtask-drop (local.get $task))
                    (if (local.get $delayed) (then (call $drain)))
                    (call $resource-drop (i32.load (i32.const 0)))
                    (i32.store (i32.const 0) (call $replacement))
                    (call $drain)
                    (call $resource-drop (i32.load (i32.const 0)))))
            (core func $connect (canon lower (func $connect) async
                (memory (core memory $memory "memory"))))
            (core func $constructed (canon lower (func $constructed)))
            (core func $drain (canon lower (func $drain)))
            (core func $replacement (canon lower (func $replacement)))
            (core func $cancel (canon subtask.cancel))
            (core func $subtask-drop (canon subtask.drop))
            (core func $resource-drop (canon resource.drop $connection))
            (core func $yield (canon thread.yield))
            (core instance $guest (instantiate $guest (with "" (instance
                (export "memory" (memory $memory "memory"))
                (export "connect" (func $connect))
                (export "constructed" (func $constructed))
                (export "drain" (func $drain))
                (export "replacement" (func $replacement))
                (export "cancel" (func $cancel))
                (export "subtask-drop" (func $subtask-drop))
                (export "resource-drop" (func $resource-drop))
                (export "yield" (func $yield))))))
            (func (export "run") async (param "delayed" bool)
                (canon lift (core func $guest "run"))))"#,
    )?;

    for (delayed, persisted) in [(false, true), (true, true), (true, false)] {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let counter = Arc::new(AtomicUsize::new(0));
        let oplog = Arc::new(InMemoryOplog::new());
        let delivery = if persisted {
            live_delivery_token(oplog.clone(), counter.clone(), tx.clone()).await
        } else {
            crate::durable_host::concurrent::CompletionDelivery::unarmed()
        };
        let delivery = Arc::new(Mutex::new(Some(delivery)));
        let mut linker = Linker::<State>::new(&engine);
        linker.root().resource(
            "connection",
            ResourceType::host::<tokio::sync::OwnedSemaphorePermit>(),
            |mut store, rep| {
                drop(
                    store
                        .data_mut()
                        .table
                        .delete(Resource::<tokio::sync::OwnedSemaphorePermit>::new_own(rep))?,
                );
                store.data_mut().drops += 1;
                Ok(())
            },
        )?;
        linker.root().func_wrap(
            "constructed",
            |store: wasmtime::StoreContextMut<'_, State>, (): ()| Ok((store.data().constructed,)),
        )?;
        linker.root().func_wrap(
            "drain",
            |mut store: wasmtime::StoreContextMut<'_, State>, (): ()| {
                drain(store.data_mut()).map_err(wasmtime::Error::from_anyhow)?;
                assert_eq!(
                    store.data().pool.available_permits(),
                    0,
                    "the guest still owns the resource"
                );
                Ok(())
            },
        )?;
        linker.root().func_wrap(
            "replacement",
            |mut store: wasmtime::StoreContextMut<'_, State>, (): ()| {
                let state = store.data_mut();
                let resource = state.table.push(state.pool.clone().try_acquire_owned()?)?;
                assert_eq!(Some(resource.rep()), state.first_rep, "exercise rep reuse");
                Ok((resource,))
            },
        )?;
        linker
            .root()
            .func_wrap_concurrent("connect", move |accessor, (): ()| {
                let sink = tx.clone();
                let delivery = delivery.lock().unwrap().take().unwrap();
                Box::pin(async move {
                    tokio::task::yield_now().await;
                    let ownership = UndeliveredRpcBinding {
                        cleanup: Some(RpcBindingCleanup {
                            span_id: SpanId::generate(),
                            rep: None,
                        }),
                        rep: Arc::new(Mutex::new(None)),
                        sink,
                    };
                    let rep = ownership.rep.clone();
                    delivery
                        .deliver_at_accessor_terminal_with_owned_result(
                            accessor,
                            || {
                                accessor.with(|mut access| {
                                    let state = access.get();
                                    let resource = state
                                        .table
                                        .push(state.pool.clone().try_acquire_owned()?)?;
                                    *rep.lock().unwrap() = Some(resource.rep());
                                    state.first_rep = Some(resource.rep());
                                    state.constructed = true;
                                    Ok::<_, anyhow::Error>((resource,))
                                })
                            },
                            Box::new(|_| {}),
                            Some(Box::new(move || ownership.transferred())),
                        )
                        .await
                        .map_err(wasmtime::Error::from_anyhow)
                })
            })?;
        let pool = Arc::new(tokio::sync::Semaphore::new(1));
        let mut store = wasmtime::Store::new(
            &engine,
            State {
                table: ResourceTable::new(),
                constructed: false,
                cleanup: rx,
                markers: Vec::new(),
                pool: pool.clone(),
                first_rep: None,
                drops: 0,
            },
        );
        let instance = linker.instantiate_async(&mut store, &component).await?;
        let run = instance.get_typed_func::<(bool,), ()>(&mut store, "run")?;
        store
            .run_concurrent(async |accessor| run.call_concurrent(accessor, (delayed,)).await)
            .await??;
        assert_eq!(store.data().drops, 2);
        assert_eq!(pool.available_permits(), 1);
        drain(store.data_mut())?;
        assert_eq!(store.data().markers.len(), usize::from(persisted));
        for mut receipt in std::mem::take(&mut store.data_mut().markers) {
            await_marker_receipt(&mut receipt).await?;
        }
        assert_eq!(counter.load(Ordering::Acquire), 0);
        assert_eq!(oplog.length().await?, u64::from(persisted));
        if persisted {
            assert!(matches!(
                oplog.read(TEST_READ, OplogIndex::INITIAL).await?,
                OplogEntry::CompletionDiscarded { .. }
            ));
        }
    }
    Ok(())
}
