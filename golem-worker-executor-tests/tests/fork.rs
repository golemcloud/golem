// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use async_trait::async_trait;

use crate::Tracing;
use golem_api_grpc::proto::golem::worker::v1::{WorkerExecutionError, worker_execution_error};
use golem_api_grpc::proto::golem::worker::{
    DurableStreamMapping, InvocationAccepted, StreamInvocationIdentity,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::durable_stream_attachment_control_response::Result as ControlResult;
use golem_api_grpc::proto::golem::workerexecutor::v1::fork_stream_slot_rejection::Reason;
use golem_api_grpc::proto::golem::workerexecutor::v1::stream_session_expiry_policy::Kind as ExpiryKind;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    AppendToStreamSlotRequest, CreateStreamSessionRequest, CreateStreamSessionSuccess,
    DurableStreamAttachmentControlRequest, ExportStreamControl, ExportStreamControlResult,
    ExternalStreamProducer, ForkStreamSlotRequest, ForkStreamSlotResponse, ForkStreamSlotSuccess,
    ReadStreamSlotRequest, ReadStreamSlotSuccess, StreamSessionExpiryPolicy,
    StreamSlotReadAdmission, TypedStreamSlotItems, append_to_stream_slot_request,
    append_to_stream_slot_response, create_stream_session_response, fork_stream_slot_response,
    read_stream_slot_response, stream_slot_invocation_outcome::Outcome, stream_slot_item,
};
use golem_common::model::InterruptKind;
use golem_common::model::account::AccountId;
use golem_common::model::agent::{
    AgentConfigEntryDto, AgentMetadataDto, AgentOrigin, AgentTypeName,
    InvocationFreshnessDisposition, ParsedAgentKey,
};
use golem_common::model::caller::Caller;
use golem_common::model::card::ScopeCard;
use golem_common::model::component::ComponentDto;
use golem_common::model::durable_stream::{
    DurableStreamReadRequest, StreamAttachmentControlRequest, StreamError, StreamSessionRecord,
    StreamTerminal,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::{
    CreateRequestKind, OplogIndex, PublicAgentInvocation, PublicOplogEntry,
};
use golem_common::model::{
    AgentFingerprint, AgentId, AgentStatus, IdempotencyKey, InvocationId, OwnedAgentId, ScanCursor,
    ScheduleId, ScheduledAction, ShardId, Timestamp,
};
use golem_common::schema::{FromSchema, SchemaValue, TypedSchemaValue};
use golem_common::serialization::{deserialize, serialize};
use golem_common::{agent_key, data_value};
use golem_schema::proto::golem::schema::SchemaValue as ProtoSchemaValue;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_test_framework::dsl::{CALL_TIMEOUT, SETTLE_TIMEOUT, TestDsl, within};
use golem_worker_executor::filesystem_snapshot_testing::with_snapshot_store;
use golem_worker_executor::services::golem_config::{
    FilesystemSnapshotUploadConfig, OplogConfig, SnapshotPolicy,
};
use golem_worker_executor::services::rpc::{
    DurableRpcInvocationResult, DurableStreamRemoteError, RemoteInvocationRpc, Rpc, RpcDemand,
    RpcError,
};
use golem_worker_executor::services::shard::ShardService;
use golem_worker_executor::storage::scheduler::SchedulerStorageError;
use golem_worker_executor::worker::target::ResolvedTarget;
use golem_worker_executor_test_utils::agent_deployments_service::DisabledEnvironmentStateService;
use golem_worker_executor_test_utils::scheduler_storage_decorator::{
    InnerSchedulerStorage, SchedulerStorageDecorator,
};
use golem_worker_executor_test_utils::{
    EmulatedWorkerService, ExecutorTest, LastUniqueId, PrecompiledComponent, RemoteRpcEvidence,
    StoredOplogView, Teardown, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, WorkerServiceOptions, agent_oplog_length,
    archived_oplog_chunks, callers, start_with_oplog_config, start_with_overrides,
    stream_reference,
};
use prost::Message;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::Notify;
use uuid::Uuid;

/// Overrides whose fork activation stays local: the executor calls an `EmulatedWorkerService`
/// with `options`, which forwards the calls back to the test executor.
async fn local_resume(options: WorkerServiceOptions) -> anyhow::Result<TestExecutorOverrides> {
    let worker_service = EmulatedWorkerService::start(options).await?;
    Ok(TestExecutorOverrides::default().with_worker_service(&worker_service))
}

/// Routes fork activation back to the single test executor instead of requiring worker-service.
pub(crate) async fn start_with_local_resume(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    lose_resume_response: bool,
) -> anyhow::Result<TestWorkerExecutor> {
    let options = if lose_resume_response {
        WorkerServiceOptions::default().lose_resume_response()
    } else {
        WorkerServiceOptions::default()
    };
    start_with_overrides(deps, context, local_resume(options).await?).await
}

/// Starts an executor with `overrides` whose fork activation stays local.
pub(crate) async fn start_with_local_resume_and(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<TestWorkerExecutor> {
    let worker_service = EmulatedWorkerService::start(WorkerServiceOptions::default()).await?;
    start_with_overrides(
        deps,
        context,
        overrides.with_worker_service(&worker_service),
    )
    .await
}

/// Starts an executor with `snapshot_policy` as its default snapshot policy, whose fork
/// activation stays local.
pub(crate) async fn start_with_local_resume_and_snapshot_policy(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    snapshot_policy: SnapshotPolicy,
) -> anyhow::Result<TestWorkerExecutor> {
    start_with_local_resume_and(
        deps,
        context,
        TestExecutorOverrides::configured(move |config| {
            config.oplog.default_snapshotting = snapshot_policy.clone();
        }),
    )
    .await
}

/// Forks `source` at `cut` into the agent with ID `target`. A test that retries one fork
/// passes the same `target` to every attempt.
pub(crate) async fn fork_worker_to(
    executor: &TestWorkerExecutor,
    source: &OwnedAgentId,
    target: &OwnedAgentId,
    cut: OplogIndex,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        ForkWorkerRequest, fork_worker_response,
    };

    let response = executor
        .client
        .clone()
        .fork_worker(ForkWorkerRequest {
            source_agent_id: Some(source.agent_id.into()),
            target_agent_id: Some(target.agent_id.into()),
            oplog_index_cutoff: cut.into(),
            environment_id: Some(source.environment_id.into()),
            component_owner_account_id: Some(executor.context.account_id.into()),
            component_owner_account_email: "test@golem".to_string(),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
            expected_fingerprint: None,
            never_live: false,
        })
        .await?
        .into_inner();
    match response.result {
        Some(fork_worker_response::Result::Success(_)) => Ok(()),
        Some(fork_worker_response::Result::Failure(error)) => {
            Err(anyhow::anyhow!("Error forking worker: {error:?}"))
        }
        None => Err(anyhow::anyhow!("Error forking worker: empty response")),
    }
}

/// A fresh ID for a fork of `source`: an ID of the source's agent type.
pub(crate) fn fresh_fork_target(source: &OwnedAgentId) -> OwnedAgentId {
    OwnedAgentId::new(
        source.environment_id,
        &AgentId::random(
            source
                .agent_id
                .type_id()
                .expect("a component agent has an agent type"),
        ),
    )
}

/// An executor whose durable streaming RPC goes through the worker service, and the evidence of
/// the sessions that the worker service forwarded.
pub struct RemoteStreamingRpc {
    pub executor: TestWorkerExecutor,
    pub evidence: Arc<RemoteRpcEvidence>,
}

/// Keeps fork activation local, but forces durable streaming RPC through the worker service.
pub(crate) async fn start_with_remote_streaming_rpc(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
) -> anyhow::Result<RemoteStreamingRpc> {
    start_with_remote_streaming_rpc_overrides(deps, context, Default::default()).await
}

/// As [`start_with_remote_streaming_rpc`], with `overrides`. Their `wrap_rpc` wraps the RPC
/// service that sends durable streaming invocations through the worker service.
pub async fn start_with_remote_streaming_rpc_overrides(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<RemoteStreamingRpc> {
    let worker_service = EmulatedWorkerService::start(
        WorkerServiceOptions::default().component_owner(context.account_id),
    )
    .await?;
    let shard = Arc::new(OnceLock::<Arc<dyn ShardService>>::new());
    let wrap_rpc = overrides.wrap_rpc.clone();
    let overrides = TestExecutorOverrides {
        wrap_shard_service: Some(Arc::new({
            let shard = shard.clone();
            move |inner| {
                let _ = shard.set(inner.clone());
                inner
            }
        })),
        wrap_rpc: Some(Arc::new({
            let worker_service = worker_service.clone();
            move |inner| {
                let remote: Arc<dyn Rpc> = Arc::new(StreamingRemoteRpc {
                    inner,
                    remote: Some(worker_service.remote_rpc(
                        shard.get().expect("shard service initialized").clone(),
                        Arc::new(DisabledEnvironmentStateService),
                    )),
                    stream_controls: None,
                });
                wrap_rpc
                    .as_ref()
                    .map_or_else(|| remote.clone(), |wrap| wrap(remote.clone()))
            }
        })),
        ..overrides
    }
    .with_worker_service(&worker_service);
    let executor = start_with_overrides(deps, context, overrides).await?;
    Ok(RemoteStreamingRpc {
        executor,
        evidence: worker_service.session_evidence(),
    })
}

/// Forwards to `inner`, except durable streaming invocations, which go to `remote` when it is
/// set. Counts the durable stream attachment controls in `stream_controls` when it is set.
struct StreamingRemoteRpc {
    inner: Arc<dyn Rpc>,
    remote: Option<RemoteInvocationRpc>,
    stream_controls: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

/// Wraps `inner` so that `stream_controls` counts every durable stream attachment control that
/// reaches it: a prepare, cancellation or finalization sent to a stream producer.
pub(crate) fn counting_stream_controls(
    inner: Arc<dyn Rpc>,
    stream_controls: Arc<std::sync::atomic::AtomicUsize>,
) -> Arc<dyn Rpc> {
    Arc::new(StreamingRemoteRpc {
        inner,
        remote: None,
        stream_controls: Some(stream_controls),
    })
}

#[async_trait]
impl Rpc for StreamingRemoteRpc {
    async fn wake_waiter(
        &self,
        waiter: &golem_worker_executor::services::rpc_waiters::RpcWaiter,
    ) -> Result<(), golem_service_base::error::worker_executor::WorkerExecutorError> {
        self.inner.wake_waiter(waiter).await
    }

    async fn relay_awaited_rpc(
        &self,
        request: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result,
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        match &self.remote {
            Some(remote) => remote.relay_awaited_rpc(request).await,
            None => self.inner.relay_awaited_rpc(request).await,
        }
    }

    async fn invocation_handle(
        &self,
        invocation_id: &golem_common::model::OwnedInvocationId,
        caller: &golem_common::model::caller::Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        operation: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation,
        auth: &AuthCtx,
        known_contracts: &[[u8; 32]],
    ) -> Result<
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess,
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        self.inner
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

    async fn create_and_initialize(
        &self,
        target: ResolvedTarget,
        exclusive: bool,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, WorkerExecutorError> {
        self.inner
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

    async fn schedule_invocation(
        &self,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: AgentFingerprint,
        request_key: golem_common::model::InvocationRequestKey,
        invocation: golem_common::model::AgentInvocation,
        scheduled_at: jiff::Timestamp,
        self_agent_id: &golem_common::model::AgentId,
        auth_ctx: &AuthCtx,
    ) -> Result<(), RpcError> {
        self.inner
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

    async fn create_demand(
        &self,
        agent: ResolvedTarget,
        method: &str,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
        created_by: AccountId,
        caller: &AgentId,
        env: &[(String, String)],
        stack: InvocationContextStack,
        callee_caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth: &AuthCtx,
        key: Option<IdempotencyKey>,
        freshness: InvocationFreshnessDisposition,
    ) -> Result<Box<dyn RpcDemand>, RpcError> {
        self.inner
            .create_demand(
                agent,
                method,
                invocation,
                created_by,
                caller,
                env,
                stack,
                callee_caller,
                ancestors,
                parent_invocation,
                config,
                auth,
                key,
                freshness,
            )
            .await
    }

    async fn invoke_and_await(
        &self,
        agent: ResolvedTarget,
        key: Option<IdempotencyKey>,
        freshness: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<golem_common::model::AgentFingerprint>,
        method: String,
        input: SchemaValue,
        created_by: AccountId,
        caller: &AgentId,
        env: &[(String, String)],
        stack: InvocationContextStack,
        callee_caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth: &AuthCtx,
        card: Option<ScopeCard>,
        awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<SchemaValue, RpcError> {
        let rpc: &dyn Rpc = match &self.remote {
            Some(remote) if awaited_rpc_proof.is_some() => remote,
            _ => self.inner.as_ref(),
        };
        rpc.invoke_and_await(
            agent,
            key,
            freshness,
            expected_callee_fingerprint,
            method,
            input,
            created_by,
            caller,
            env,
            stack,
            callee_caller,
            ancestors,
            parent_invocation,
            config,
            auth,
            card,
            awaited_rpc_proof,
        )
        .await
    }

    async fn invoke_and_await_streaming(
        &self,
        agent: ResolvedTarget,
        key: IdempotencyKey,
        method: String,
        input: ProtoSchemaValue,
        mappings: Vec<DurableStreamMapping>,
        fingerprint: AgentFingerprint,
        attempt: uuid::Uuid,
        origin: StreamInvocationIdentity,
        accepted: tokio::sync::oneshot::Sender<InvocationAccepted>,
        created_by: AccountId,
        caller: &AgentId,
        env: &[(String, String)],
        stack: InvocationContextStack,
        callee_caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth: &AuthCtx,
        card: Option<ScopeCard>,
        awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<DurableRpcInvocationResult, RpcError> {
        let Some(remote) = &self.remote else {
            return self
                .inner
                .invoke_and_await_streaming(
                    agent,
                    key,
                    method,
                    input,
                    mappings,
                    fingerprint,
                    attempt,
                    origin,
                    accepted,
                    created_by,
                    caller,
                    env,
                    stack,
                    callee_caller,
                    ancestors,
                    parent_invocation,
                    config,
                    auth,
                    card,
                    awaited_rpc_proof,
                )
                .await;
        };
        remote
            .invoke_and_await_streaming(
                agent,
                key,
                method,
                input,
                mappings,
                fingerprint,
                attempt,
                origin,
                accepted,
                created_by,
                caller,
                env,
                stack,
                callee_caller,
                ancestors,
                parent_invocation,
                config,
                auth,
                card,
                awaited_rpc_proof,
            )
            .await
    }

    async fn control_durable_stream_attachment(
        &self,
        request: StreamAttachmentControlRequest,
        auth: &AuthCtx,
    ) -> Result<bool, DurableStreamRemoteError<RpcError>> {
        if let Some(stream_controls) = &self.stream_controls {
            stream_controls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.inner
            .control_durable_stream_attachment(request, auth)
            .await
    }

    async fn read_durable_stream_segment(
        &self,
        request: DurableStreamReadRequest,
        auth: &AuthCtx,
    ) -> Result<Vec<u8>, DurableStreamRemoteError<RpcError>> {
        self.inner.read_durable_stream_segment(request, auth).await
    }

    async fn invoke(
        &self,
        agent: ResolvedTarget,
        key: Option<IdempotencyKey>,
        freshness: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<golem_common::model::AgentFingerprint>,
        method: String,
        input: SchemaValue,
        created_by: AccountId,
        caller: &AgentId,
        env: &[(String, String)],
        stack: InvocationContextStack,
        callee_caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth: &AuthCtx,
    ) -> Result<(), RpcError> {
        self.inner
            .invoke(
                agent,
                key,
                freshness,
                expected_callee_fingerprint,
                method,
                input,
                created_by,
                caller,
                env,
                stack,
                callee_caller,
                ancestors,
                parent_invocation,
                config,
                auth,
            )
            .await
    }
}

/// The route scope of the stream sessions and slot requests of these tests.
const ROUTE_SCOPE: &str = "[\"environment\",\"1\",\"route\"]";
/// Another route of the same environment, which must not see the sessions of `ROUTE_SCOPE`.
const OTHER_ROUTE_SCOPE: &str = "[\"environment\",\"1\",\"other-route\"]";
/// The byte budget of a slot read.
const MAX_READ_BYTES: u64 = 1_000_000;
/// The byte budget of an export fork that the fork does not exceed.
const MAX_COPIED_BYTES: u64 = 64 * 1024 * 1024;
/// The fork rate of an export fork that the forks of a test do not reach.
const MAX_FORKS_PER_SECOND: u32 = 100;

/// A TTL that does not elapse during a test.
const LONG_TTL_SECONDS: u64 = 3_600;
/// The sliding TTL of the session whose refreshes are coalesced.
const SLIDING_TTL_SECONDS: u64 = 30;
/// The TTL of a valid export fork after a rejected one.
const FORK_TTL_SECONDS: u64 = 60;
/// The TTL of the session that expires while the executor is down.
const RESTART_SESSION_TTL_SECONDS: u64 = 1;
/// The TTL of the session that expires after its invocation started.
const EXPIRY_AFTER_START_TTL_SECONDS: u64 = 3;
/// A TTL that has elapsed as soon as the session or the fork exists.
const EXPIRED_TTL_SECONDS: u64 = 0;
/// A TTL whose deadline overflows.
const OVERFLOWING_TTL_SECONDS: u64 = 10_000_000_000_000_000;

/// Advances the clock between two requests, so that a refresh of a `LONG_TTL_SECONDS` deadline
/// would show. Such a refresh needs an extension of a tenth of the TTL, so none happens.
const CLOCK_TICK: Duration = Duration::from_millis(5);
/// Longer than the minimum extension of a sliding deadline, which is a tenth of the TTL: 3 s for
/// `SLIDING_TTL_SECONDS`. After this wait, a touching request refreshes the deadline.
const PAST_MIN_EXTENSION: Duration = Duration::from_millis(3_100);
/// Longer than `RESTART_SESSION_TTL_SECONDS`, so the session expires while the executor is down.
const PAST_RESTART_TTL: Duration = Duration::from_millis(1_100);
/// How long a test waits for a session to become ready.
const READY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a test waits for a session or a fork target to expire.
const EXPIRY_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a test reads an expiring fork target again.
const EXPIRY_POLL: Duration = Duration::from_millis(20);
/// How long a test appends until the oplog prefix is archived.
const ARCHIVE_DEADLINE: Duration = Duration::from_secs(60);
/// How long a test waits between two appends once an archive exists.
const ARCHIVE_POLL: Duration = Duration::from_millis(100);
/// How often, and how many times, a test checks whether the held snapshot copy started.
const HELD_COPY_POLL: Duration = Duration::from_millis(50);
const HELD_COPY_POLLS: usize = 600;
/// How long the held snapshot copy stays held after it started, so that the second attempt of
/// the fork reaches it.
const SECOND_ATTEMPT_GRACE: Duration = Duration::from_secs(2);

/// The public session `session` of the `echo` invocation on `agent`, whose stream input is the
/// slot `input`.
#[derive(Clone)]
struct SlotSession {
    agent: AgentId,
    environment_id: EnvironmentId,
    session: String,
}

impl SlotSession {
    /// The explicit creation of the session, with a stream input and `expiry` as its expiry
    /// policy.
    fn create(
        &self,
        executor: &TestWorkerExecutor,
        component: &ComponentDto,
        expiry: Option<ExpiryKind>,
    ) -> anyhow::Result<CreateStreamSessionRequest> {
        let mut start = executor
            .invocation(component, "echo")
            .on_agent(&OwnedAgentId::new(self.environment_id, &self.agent))
            .idempotency_key(&IdempotencyKey::new(self.session.clone()))
            .input_record(vec![stream_reference(0)])
            .build()?;
        start.auth_ctx = Some(AuthCtx::System.into());
        start.attempt_id = Some(Uuid::new_v4().into());
        Ok(CreateStreamSessionRequest {
            route_scope: ROUTE_SCOPE.into(),
            public_session_id: self.session.clone(),
            expiry_policy: expiry.map(|kind| StreamSessionExpiryPolicy { kind: Some(kind) }),
            invocation: Some(start),
        })
    }

    /// A read of the `input` slot that refreshes the session's expiry, decided on the
    /// invocation `invocation_key`.
    fn touching_read(
        &self,
        invocation_key: Option<golem_schema::proto::golem::common::Uuid>,
    ) -> ReadStreamSlotRequest {
        ReadStreamSlotRequest {
            invocation_key,
            ..self.read(StreamSlotReadAdmission::TouchingOriginGet)
        }
    }

    /// A read of the `input` slot with `admission`, which returns no items.
    fn read(&self, admission: StreamSlotReadAdmission) -> ReadStreamSlotRequest {
        ReadStreamSlotRequest {
            route_scope: ROUTE_SCOPE.into(),
            agent_id: Some(self.agent.into()),
            environment_id: Some(self.environment_id.into()),
            auth_ctx: Some(AuthCtx::System.into()),
            session: self.session.clone(),
            slot: "input".into(),
            expected_method: "echo".into(),
            max_items: 0,
            max_bytes: MAX_READ_BYTES,
            admission: admission as i32,
            ..Default::default()
        }
    }

    /// An append of the string `value` to the `input` slot by the producer `writer` at
    /// `sequence`.
    fn append(&self, value: &str, sequence: u64) -> anyhow::Result<AppendToStreamSlotRequest> {
        let value = ProtoSchemaValue::try_from(SchemaValue::String(value.into()))
            .map_err(anyhow::Error::msg)?
            .encode_to_vec();
        Ok(AppendToStreamSlotRequest {
            route_scope: ROUTE_SCOPE.into(),
            agent_id: Some(self.agent.into()),
            environment_id: Some(self.environment_id.into()),
            auth_ctx: Some(AuthCtx::System.into()),
            session: self.session.clone(),
            slot: "input".into(),
            expected_method: "echo".into(),
            payload: Some(append_to_stream_slot_request::Payload::Values(
                TypedStreamSlotItems {
                    values: vec![value],
                },
            )),
            close: false,
            producer: Some(ExternalStreamProducer {
                id: "writer".into(),
                epoch: 0,
                sequence,
            }),
        })
    }

    /// An export fork of the `input` slot into `target`, which admits one fork of the session.
    fn fork(&self, target: AgentId) -> ForkStreamSlotRequest {
        ForkStreamSlotRequest {
            route_scope: ROUTE_SCOPE.into(),
            source_agent_id: Some(self.agent.into()),
            target_agent_id: Some(target.into()),
            environment_id: Some(self.environment_id.into()),
            auth_ctx: Some(AuthCtx::System.into()),
            session: self.session.clone(),
            slot: "input".into(),
            expected_method: "echo".into(),
            source_path: "/source/input".into(),
            max_forks_per_session: 1,
            max_forks_per_second: MAX_FORKS_PER_SECOND,
            max_copied_bytes: MAX_COPIED_BYTES,
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        }
    }
}

async fn create_session(
    executor: &TestWorkerExecutor,
    request: CreateStreamSessionRequest,
) -> anyhow::Result<CreateStreamSessionSuccess> {
    let result = executor
        .client
        .clone()
        .create_stream_session(request)
        .await?
        .into_inner()
        .result;
    let Some(create_stream_session_response::Result::Success(created)) = result else {
        anyhow::bail!("{result:?}");
    };
    Ok(created)
}

async fn read_slot(
    executor: &TestWorkerExecutor,
    request: ReadStreamSlotRequest,
) -> anyhow::Result<read_stream_slot_response::Result> {
    executor
        .client
        .clone()
        .read_stream_slot(request)
        .await?
        .into_inner()
        .message()
        .await?
        .and_then(|response| response.result)
        .ok_or_else(|| anyhow::anyhow!("the read returned no result"))
}

async fn read_success(
    executor: &TestWorkerExecutor,
    request: ReadStreamSlotRequest,
) -> anyhow::Result<ReadStreamSlotSuccess> {
    match read_slot(executor, request).await? {
        read_stream_slot_response::Result::Success(read) => Ok(read),
        other => anyhow::bail!("{other:?}"),
    }
}

async fn fork_slot(
    executor: &TestWorkerExecutor,
    request: ForkStreamSlotRequest,
) -> anyhow::Result<ForkStreamSlotResponse> {
    Ok(executor
        .client
        .clone()
        .fork_stream_slot(request)
        .await?
        .into_inner())
}

fn rejected_for(response: &ForkStreamSlotResponse, reason: Reason) -> bool {
    matches!(&response.result, Some(fork_stream_slot_response::Result::Rejected(rejection))
        if rejection.reason == reason as i32)
}

/// One page of the agents of the `GolemHostApi` type.
struct AgentPage {
    cursor: Option<ScanCursor>,
    agents: Vec<AgentMetadataDto>,
}

/// The first page, of up to 100 agents, of the `GolemHostApi` agents of `component`.
async fn agents_of_type(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
) -> anyhow::Result<AgentPage> {
    let (cursor, agents) = executor
        .get_workers_metadata(
            &component.environment_id,
            &AgentTypeName("GolemHostApi".to_string()),
            None,
            ScanCursor::default(),
            100,
            true,
        )
        .await?;
    Ok(AgentPage { cursor, agents })
}

/// The caller that a fork of `source_id` records: `account` as the original caller and the
/// forking agent, with `fingerprint`, as the immediate caller.
fn fork_caller(
    source_id: &OwnedAgentId,
    source: &ParsedAgentKey,
    fingerprint: AgentFingerprint,
    account: Caller,
) -> Caller {
    Caller {
        immediate: callers::agent_in(
            source_id.agent_id,
            source.agent_type.clone(),
            fingerprint,
            source_id.environment_id,
        )
        .immediate,
        ..account
    }
}

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// The source agent, its session and its export fork, which the phases of
/// `exported_fork_initial_content_and_receipt_survive_lost_resume_response` share.
struct ExportFork {
    component: ComponentDto,
    source: OwnedAgentId,
    target: AgentId,
    slot: SlotSession,
    /// The export fork of the session into `target`, with initial content.
    request: ForkStreamSlotRequest,
    created: CreateStreamSessionSuccess,
    /// The deadline of the session, which reads and appends do not move.
    deadline: u64,
}

#[test]
#[timeout("120s")]
async fn exported_fork_initial_content_and_receipt_survive_lost_resume_response(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        component,
        local_resume(WorkerServiceOptions::default().lose_resume_response()).await?,
    )
    .await?;
    let fork = create_and_read_phase(&executor, component).await?;
    let prefix_offset = append_phase(&executor, &fork).await?;
    lost_resume_fork_phase(&executor, &fork).await?;
    let (executor, receipt) = reconstructed_admission_phase(executor, &fork, prefix_offset).await?;
    fork_contents_phase(&executor, &fork, &receipt).await?;
    fork_limit_phase(&executor, &fork).await?;
    expiry_phases(executor, deps, &context, &fork).await
}

/// Creates the session twice, then reads it on its route and on another route. Neither the
/// replayed creation nor a read moves its deadline.
async fn create_and_read_phase(
    executor: &TestWorkerExecutor,
    component: ComponentDto,
) -> anyhow::Result<ExportFork> {
    let source = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "export-fork-retry"),
        )
        .await?;
    let target = fresh_fork_target(&source).agent_id;
    let slot = SlotSession {
        agent: source.agent_id,
        environment_id: component.environment_id,
        session: Uuid::new_v4().to_string(),
    };
    let create_request = || {
        slot.create(
            executor,
            &component,
            Some(ExpiryKind::TtlSeconds(LONG_TTL_SECONDS)),
        )
    };
    let created = create_session(executor, create_request()?).await?;
    assert_eq!(created.session, slot.session);
    assert_ne!(
        InvocationId::from(
            created
                .invocation_key
                .expect("creation returns the internal invocation key")
        )
        .to_string(),
        slot.session,
        "durable public session IDs must not become invocation idempotency keys"
    );
    let replayed = create_session(executor, create_request()?).await?;
    assert!(replayed.replayed);
    assert_eq!(replayed.invocation_key, created.invocation_key);
    assert_eq!(
        replayed.expiry_deadline_millis,
        created.expiry_deadline_millis
    );
    let initial_deadline = created
        .expiry_deadline_millis
        .expect("sliding session has a deadline");
    let head = read_success(executor, slot.read(StreamSlotReadAdmission::Head)).await?;
    assert_eq!(head.expiry_deadline_millis, Some(initial_deadline));
    for (admission, invocation_key) in [
        (StreamSlotReadAdmission::Head, None),
        (
            StreamSlotReadAdmission::Continuation,
            created.invocation_key,
        ),
    ] {
        let other_route = ReadStreamSlotRequest {
            route_scope: OTHER_ROUTE_SCOPE.into(),
            invocation_key,
            ..slot.read(admission)
        };
        assert!(matches!(
            read_slot(executor, other_route).await?,
            read_stream_slot_response::Result::NotFound(_)
        ));
    }
    tokio::time::sleep(CLOCK_TICK).await;
    let touched = read_success(executor, slot.touching_read(created.invocation_key)).await?;
    let touched_deadline = touched.expiry_deadline_millis.unwrap();
    assert_eq!(touched_deadline, initial_deadline);
    tokio::time::sleep(CLOCK_TICK).await;
    let continuation = read_success(
        executor,
        ReadStreamSlotRequest {
            invocation_key: touched.invocation_key,
            ..slot.read(StreamSlotReadAdmission::Continuation)
        },
    )
    .await?;
    assert_eq!(continuation.expiry_deadline_millis, Some(touched_deadline));
    let request = ForkStreamSlotRequest {
        initial_content: br#"["fork-initial", "fork-second"]"#.to_vec(),
        ..slot.fork(target)
    };
    Ok(ExportFork {
        component,
        source,
        target,
        slot,
        request,
        created,
        deadline: touched_deadline,
    })
}

/// Appends to the source slot once, again as a duplicate, and with a sequence gap. None of them
/// moves the deadline. Returns the offset of the accepted append.
async fn append_phase(executor: &TestWorkerExecutor, fork: &ExportFork) -> anyhow::Result<Vec<u8>> {
    let initial_append = fork.slot.append("shared", 0)?;
    tokio::time::sleep(CLOCK_TICK).await;
    let accepted = executor
        .client
        .clone()
        .append_to_stream_slot(initial_append.clone())
        .await?
        .into_inner();
    let Some(append_to_stream_slot_response::Result::Accepted(prefix)) = accepted.result else {
        anyhow::bail!("{accepted:?}");
    };
    let append_deadline = accepted.expiry_deadline_millis.unwrap();
    assert_eq!(append_deadline, fork.deadline);
    tokio::time::sleep(CLOCK_TICK).await;
    let duplicate = executor
        .client
        .clone()
        .append_to_stream_slot(initial_append)
        .await?
        .into_inner();
    assert!(matches!(
        duplicate.result,
        Some(append_to_stream_slot_response::Result::Duplicate(_))
    ));
    let duplicate_deadline = duplicate.expiry_deadline_millis.unwrap();
    assert_eq!(duplicate_deadline, append_deadline);
    let gap = executor
        .client
        .clone()
        .append_to_stream_slot(fork.slot.append("gap", 3)?)
        .await?
        .into_inner();
    assert!(matches!(
        gap.result,
        Some(append_to_stream_slot_response::Result::SequenceGap(_))
    ));
    assert_eq!(gap.expiry_deadline_millis, Some(duplicate_deadline));
    Ok(prefix.offset)
}

/// A fork over its byte budget is rejected. The fork whose resume response is lost fails after
/// it committed its snapshot. The fork target then has a writer state of its own.
async fn lost_resume_fork_phase(
    executor: &TestWorkerExecutor,
    fork: &ExportFork,
) -> anyhow::Result<()> {
    let too_large = ForkStreamSlotRequest {
        max_copied_bytes: 0,
        ..fork.request.clone()
    };
    let rejected = fork_slot(executor, too_large).await?;
    assert!(rejected_for(&rejected, Reason::TooLarge), "{rejected:?}");
    // Keep the session writable, but unload its guest so no guest commit can consume the
    // hook or flush the injected entry before the fork commits its captured horizon.
    let suspend_timeout = Duration::from_secs(30);
    executor
        .interrupt_loaded_worker(
            &fork.source.agent_id,
            InterruptKind::Suspend(Timestamp::now_utc()),
        )
        .await?;
    executor
        .wait_for_status(&fork.source, AgentStatus::Suspended, suspend_timeout)
        .await?;
    tokio::time::timeout(suspend_timeout, async {
        while executor.worker_is_loaded(&fork.source).await {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    executor.append_after_next_oplog_commit(&fork.source.agent_id);
    let lost = fork_slot(executor, fork.request.clone()).await?;
    let Some(fork_stream_slot_response::Result::Failure(failure)) = lost.result else {
        anyhow::bail!("the fork with a lost resume response must fail: {lost:?}");
    };
    let failure = WorkerExecutorError::try_from(failure).map_err(anyhow::Error::msg)?;
    assert!(
        matches!(
            &failure,
            WorkerExecutorError::FailedToResumeAgent { reason, .. }
                if matches!(
                    reason.as_ref(),
                    WorkerExecutorError::Runtime { details }
                        if details == "lost fork resume response"
                )
        ),
        "fork snapshot must be committed before staging: {failure:?}"
    );
    let target_slot = SlotSession {
        agent: fork.target,
        ..fork.slot.clone()
    };
    let fork_append = executor
        .client
        .clone()
        .append_to_stream_slot(target_slot.append("fork-writer", 0)?)
        .await?
        .into_inner();
    assert!(
        matches!(
            fork_append.result,
            Some(append_to_stream_slot_response::Result::Accepted(_))
        ),
        "fork must not inherit writer state: {fork_append:?}"
    );
    let accepted = executor
        .client
        .clone()
        .append_to_stream_slot(fork.slot.append("source-only", 1)?)
        .await?
        .into_inner();
    assert!(
        matches!(
            accepted.result,
            Some(append_to_stream_slot_response::Result::Accepted(_))
        ),
        "source must remain writable after the fork: {accepted:?}"
    );
    Ok(())
}

/// The admission of the lost fork survives a restart: its retry, with no budget left, replays
/// the receipt of the first cut. Returns the restarted executor and the receipt.
async fn reconstructed_admission_phase(
    executor: TestWorkerExecutor,
    fork: &ExportFork,
    prefix_offset: Vec<u8>,
) -> anyhow::Result<(TestWorkerExecutor, ForkStreamSlotSuccess)> {
    // Live admission must be folded before any status-cache eviction or full oplog refold.
    let live_admissions = executor
        .export_fork_admissions(&fork.source.agent_id)
        .await?;
    assert_eq!(live_admissions.reservations.len(), 1);
    assert!(live_admissions.reservations.contains_key(&fork.target));
    assert_eq!(
        live_admissions.session_counts.get(&fork.slot.session),
        Some(&1)
    );
    executor.shutdown_and_wait_for_invocation_loops().await?;
    let admitted_before_restart = executor
        .export_fork_admission_records(&fork.source.agent_id)
        .await?;
    assert_eq!(admitted_before_restart.len(), 1);
    executor.remove_cached_status(&fork.source.agent_id).await?;
    let executor = executor.restart(Teardown::Drop).await?;
    let retry = ForkStreamSlotRequest {
        max_forks_per_session: 0,
        max_forks_per_second: 0,
        max_copied_bytes: 0,
        ..fork.request.clone()
    };
    let retried = fork_slot(&executor, retry).await?;
    let Some(fork_stream_slot_response::Result::Success(receipt)) = retried.result else {
        anyhow::bail!("{retried:?}");
    };
    assert!(receipt.replayed);
    assert_ne!(receipt.invocation_key, fork.created.invocation_key);
    assert_eq!(
        receipt.fork_offset, prefix_offset,
        "default tail must retain the first cut"
    );
    let admitted_after_restart = executor
        .export_fork_admission_records(&fork.source.agent_id)
        .await?;
    assert_eq!(admitted_after_restart, admitted_before_restart);
    let reconstructed = executor
        .export_fork_admissions(&fork.source.agent_id)
        .await?;
    assert_eq!(reconstructed.reservations.len(), 1);
    assert_eq!(
        reconstructed.reservations[&fork.target].request_hash,
        admitted_before_restart[0].request_hash
    );
    assert_eq!(
        reconstructed.session_counts.get(&fork.slot.session),
        Some(&1)
    );
    assert_eq!(
        reconstructed.updated_millis,
        admitted_before_restart[0].updated_millis
    );
    assert_eq!(
        reconstructed.credit_millis,
        Some(admitted_before_restart[0].credit_millis)
    );
    Ok((executor, receipt))
}

/// The source and the fork target read their own items. The target becomes ready, and a fork of
/// the target is created once and then replayed.
async fn fork_contents_phase(
    executor: &TestWorkerExecutor,
    fork: &ExportFork,
    receipt: &ForkStreamSlotSuccess,
) -> anyhow::Result<()> {
    for (agent, expected) in [
        (fork.source.agent_id, vec!["shared", "source-only"]),
        (
            fork.target,
            vec!["shared", "fork-initial", "fork-second", "fork-writer"],
        ),
    ] {
        let agent_slot = SlotSession {
            agent,
            ..fork.slot.clone()
        };
        let read = read_success(
            executor,
            ReadStreamSlotRequest {
                max_items: 100,
                ..agent_slot.read(StreamSlotReadAdmission::Head)
            },
        )
        .await?;
        let actual = read
            .items
            .iter()
            .map(|item| {
                let Some(stream_slot_item::Content::Value(bytes)) = &item.content else {
                    panic!("expected typed item")
                };
                SchemaValue::try_from(ProtoSchemaValue::decode(bytes.as_slice()).unwrap()).unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            expected
                .into_iter()
                .map(|value| SchemaValue::String(value.into()))
                .collect::<Vec<_>>()
        );
        if agent == fork.target {
            assert_eq!(read.fork, Some(receipt.clone()));
            assert_eq!(read.invocation_key, receipt.invocation_key);
            assert!(matches!(
                read.expiry_policy.and_then(|policy| policy.kind),
                Some(ExpiryKind::TtlSeconds(LONG_TTL_SECONDS))
            ));
            assert!(read.expiry_deadline_millis.is_some());
        }
    }
    // A session is ready when its invocation has prepared its slots. The worker service reads
    // with `WaitReady` before it appends, because an append does not wait for the preparation.
    // The session of a fork target is ready when the copy of the source invocation is prepared.
    let target_slot = SlotSession {
        agent: fork.target,
        ..fork.slot.clone()
    };
    let ready = within(
        READY_TIMEOUT,
        format!("the session of {} to become ready", fork.target),
        read_success(
            executor,
            ReadStreamSlotRequest {
                max_bytes: 0,
                ..target_slot.read(StreamSlotReadAdmission::WaitReady)
            },
        ),
    )
    .await??;
    assert!(!ready.queued);
    let nested_target = fresh_fork_target(&fork.source).agent_id;
    let nested = ForkStreamSlotRequest {
        source_agent_id: Some(fork.target.into()),
        target_agent_id: Some(nested_target.into()),
        source_path: "/source/nested-input".into(),
        ..fork.request.clone()
    };
    let nested_created = fork_slot(executor, nested.clone()).await?;
    let Some(fork_stream_slot_response::Result::Success(nested_created)) = nested_created.result
    else {
        anyhow::bail!("{nested_created:?}");
    };
    assert!(!nested_created.replayed);
    assert_ne!(nested_created.invocation_key, receipt.invocation_key);
    let nested_replayed = fork_slot(executor, nested).await?;
    let Some(fork_stream_slot_response::Result::Success(nested_replayed)) = nested_replayed.result
    else {
        anyhow::bail!("{nested_replayed:?}");
    };
    assert!(nested_replayed.replayed);
    assert_eq!(
        nested_replayed.invocation_key,
        nested_created.invocation_key
    );
    Ok(())
}

/// Conflicting, over-count and rate-limited forks are rejected. A rejected expiry policy does
/// not consume fork admission, and an expired fork target is not replayed. Each valid fork of
/// this phase raises `max_forks_per_session` past the forks the session admitted before it.
async fn fork_limit_phase(executor: &TestWorkerExecutor, fork: &ExportFork) -> anyhow::Result<()> {
    let conflict = ForkStreamSlotRequest {
        sub_offset: 1,
        ..fork.request.clone()
    };
    let rejected = fork_slot(executor, conflict).await?;
    assert!(rejected_for(&rejected, Reason::Conflict));
    let mut over_count = ForkStreamSlotRequest {
        target_agent_id: Some(fresh_fork_target(&fork.source).agent_id.into()),
        ..fork.request.clone()
    };
    let rejected = fork_slot(executor, over_count.clone()).await?;
    assert!(rejected_for(&rejected, Reason::Conflict), "{rejected:?}");
    over_count.max_forks_per_session = 2;
    over_count.max_forks_per_second = 0;
    let rejected = fork_slot(executor, over_count).await?;
    assert!(
        matches!(rejected.result, Some(fork_stream_slot_response::Result::Rejected(ref rejection)) if rejection.reason == Reason::RateLimited as i32 && rejection.retry_after_seconds > 0),
        "{rejected:?}"
    );

    // Invalid expiry policies must not reserve the target or consume admission.
    let overflow_target = fresh_fork_target(&fork.source).agent_id;
    let overflowing = ForkStreamSlotRequest {
        target_agent_id: Some(overflow_target.into()),
        max_forks_per_session: 2,
        expiry_policy: Some(StreamSessionExpiryPolicy {
            kind: Some(ExpiryKind::TtlSeconds(OVERFLOWING_TTL_SECONDS)),
        }),
        ..fork.request.clone()
    };
    let rejected = fork_slot(executor, overflowing).await?;
    assert!(matches!(
        rejected.result,
        Some(fork_stream_slot_response::Result::Rejected(_))
    ));
    let valid_after_rejection = ForkStreamSlotRequest {
        target_agent_id: Some(overflow_target.into()),
        max_forks_per_session: 2,
        expiry_policy: Some(StreamSessionExpiryPolicy {
            kind: Some(ExpiryKind::TtlSeconds(FORK_TTL_SECONDS)),
        }),
        ..fork.request.clone()
    };
    let accepted = fork_slot(executor, valid_after_rejection).await?;
    assert!(
        matches!(
            accepted.result,
            Some(fork_stream_slot_response::Result::Success(_))
        ),
        "a rejected expiry policy consumed fork admission: {accepted:?}"
    );

    // Out-of-range absolute deadlines must not reserve the target or consume admission.
    let out_of_range_target = fresh_fork_target(&fork.source).agent_id;
    let out_of_range = ForkStreamSlotRequest {
        target_agent_id: Some(out_of_range_target.into()),
        max_forks_per_session: 4,
        expiry_policy: Some(StreamSessionExpiryPolicy {
            kind: Some(ExpiryKind::ExpiresAtMillis(u64::MAX)),
        }),
        ..fork.request.clone()
    };
    let _rejected = fork_slot(executor, out_of_range).await;
    let valid_after_rejection = ForkStreamSlotRequest {
        target_agent_id: Some(out_of_range_target.into()),
        max_forks_per_session: 4,
        expiry_policy: Some(StreamSessionExpiryPolicy {
            kind: Some(ExpiryKind::TtlSeconds(FORK_TTL_SECONDS)),
        }),
        ..fork.request.clone()
    };
    let accepted = fork_slot(executor, valid_after_rejection).await?;
    assert!(
        matches!(
            accepted.result,
            Some(fork_stream_slot_response::Result::Success(_))
        ),
        "a rejected out-of-range absolute expiry consumed fork admission: {accepted:?}"
    );

    // An expiry that elapses during staging must not reserve the target or consume admission.
    let expiring_during_publication_target = fresh_fork_target(&fork.source).agent_id;
    let now_millis = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64;
    let expires_during_publication = ForkStreamSlotRequest {
        target_agent_id: Some(expiring_during_publication_target.into()),
        max_forks_per_session: 6,
        expiry_policy: Some(StreamSessionExpiryPolicy {
            kind: Some(ExpiryKind::ExpiresAtMillis(now_millis + 1)),
        }),
        ..fork.request.clone()
    };
    let _rejected = fork_slot(executor, expires_during_publication).await;
    let valid_after_rejection = ForkStreamSlotRequest {
        target_agent_id: Some(expiring_during_publication_target.into()),
        max_forks_per_session: 6,
        expiry_policy: Some(StreamSessionExpiryPolicy {
            kind: Some(ExpiryKind::TtlSeconds(FORK_TTL_SECONDS)),
        }),
        ..fork.request.clone()
    };
    let accepted = fork_slot(executor, valid_after_rejection).await?;
    assert!(
        matches!(
            accepted.result,
            Some(fork_stream_slot_response::Result::Success(_))
        ),
        "an absolute expiry that elapsed during publication reserved the target: {accepted:?}"
    );

    let expiring_target = fresh_fork_target(&fork.source).agent_id;
    let expiring_request = ForkStreamSlotRequest {
        target_agent_id: Some(expiring_target.into()),
        max_forks_per_session: 5,
        expiry_policy: Some(StreamSessionExpiryPolicy {
            kind: Some(ExpiryKind::TtlSeconds(EXPIRED_TTL_SECONDS)),
        }),
        ..fork.request.clone()
    };
    let expiring = fork_slot(executor, expiring_request.clone()).await?;
    let Some(fork_stream_slot_response::Result::Success(expiring)) = expiring.result else {
        anyhow::bail!("{expiring:?}");
    };
    assert_ne!(expiring.invocation_key, fork.created.invocation_key);
    let expiring_slot = SlotSession {
        agent: expiring_target,
        ..fork.slot.clone()
    };
    within(EXPIRY_TIMEOUT, "the fork target to expire", async {
        loop {
            let read = read_slot(
                executor,
                ReadStreamSlotRequest {
                    max_bytes: 0,
                    ..expiring_slot.read(StreamSlotReadAdmission::Head)
                },
            )
            .await?;
            if matches!(read, read_stream_slot_response::Result::NotFound(_)) {
                return anyhow::Ok(());
            }
            tokio::time::sleep(EXPIRY_POLL).await;
        }
    })
    .await??;
    let retry_after_target_expiry = fork_slot(executor, expiring_request).await?;
    assert!(
        rejected_for(&retry_after_target_expiry, Reason::NotFound),
        "an expired target receipt must not be replayed: {retry_after_target_expiry:?}"
    );
    Ok(())
}

/// A session queued behind the open session of the source expires without starting, and a
/// scheduled expiry that is due while the executor is down is committed after the restart. Neither
/// session ID starts an invocation again, also after the restart.
async fn expiry_phases(
    executor: TestWorkerExecutor,
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    fork: &ExportFork,
) -> anyhow::Result<()> {
    // Keep input open on a healthy owner, independent of the failed lost-response session.
    let source = executor
        .start_agent(
            &fork.component.id,
            agent_key!("DurableStreamAgent", "export-fork-expiry"),
        )
        .await?;
    let slot = SlotSession {
        agent: source.agent_id,
        session: Uuid::new_v4().to_string(),
        ..fork.slot.clone()
    };
    create_session(&executor, slot.create(&executor, &fork.component, None)?).await?;
    within(
        READY_TIMEOUT,
        "the healthy expiry session to become ready",
        read_success(
            &executor,
            ReadStreamSlotRequest {
                max_bytes: 0,
                ..slot.read(StreamSlotReadAdmission::WaitReady)
            },
        ),
    )
    .await??;
    // The session stays queued, so expiry requests cancellation without prepared streams.
    let expired_slot = SlotSession {
        session: Uuid::new_v4().to_string(),
        ..slot.clone()
    };
    let expired_request = expired_slot.create(
        &executor,
        &fork.component,
        Some(ExpiryKind::TtlSeconds(EXPIRED_TTL_SECONDS)),
    )?;
    let first = create_session(&executor, expired_request.clone()).await?;
    let first_key: InvocationId = first.invocation_key.unwrap().into();
    executor
        .wait_for_oplog(
            &source,
            EXPIRY_TIMEOUT,
            "the scheduled stream expiry to be committed",
            |oplog| {
                oplog.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::StreamSession(session)
                    if matches!(
                        StreamSessionRecord::from_value(session.record.value()).unwrap(),
                        StreamSessionRecord::Expired(ref record)
                            if record.session_key == first_key
                    ))
                })
            },
        )
        .await?;
    let expiry_records = executor.stream_session_records(&source).await?;
    assert!(expiry_records.iter().any(|record| {
        matches!(record, StreamSessionRecord::CancelRequested(record)
            if record.session_key.idempotency_key() == &first_key)
    }));
    assert!(!expiry_records.iter().any(|record| {
        matches!(record, StreamSessionRecord::Prepared(record) if record.session_key == first_key)
            || matches!(record, StreamSessionRecord::ConsumerCancelIntent(record)
                if record.consumer_invocation == first_key)
    }));
    let expired = read_slot(
        &executor,
        ReadStreamSlotRequest {
            max_bytes: 0,
            ..expired_slot.read(StreamSlotReadAdmission::Head)
        },
    )
    .await?;
    assert!(matches!(
        expired,
        read_stream_slot_response::Result::NotFound(_)
    ));
    assert_session_id_expired(&executor, expired_request.clone()).await?;

    let restart_slot = SlotSession {
        session: Uuid::new_v4().to_string(),
        ..slot
    };
    let restart_request = restart_slot.create(
        &executor,
        &fork.component,
        Some(ExpiryKind::TtlSeconds(RESTART_SESSION_TTL_SECONDS)),
    )?;
    let created_before_restart = create_session(&executor, restart_request.clone()).await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    tokio::time::sleep(PAST_RESTART_TTL).await;
    let executor = start_with_local_resume(deps, context, false).await?;
    executor
        .wait_for_oplog(
            &source,
            EXPIRY_TIMEOUT,
            "the scheduled stream expiry to recover after the restart",
            |oplog| {
                oplog.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::StreamSession(session)
                    if matches!(
                        StreamSessionRecord::from_value(session.record.value()).unwrap(),
                        StreamSessionRecord::Expired(ref record)
                            if Some(record.session_key)
                                == created_before_restart.invocation_key.map(Into::into)
                    ))
                })
            },
        )
        .await?;
    // Both session IDs stay expired in the agent that the new executor loaded from its oplog.
    assert_session_id_expired(&executor, expired_request).await?;
    assert_session_id_expired(&executor, restart_request).await?;
    Ok(())
}

/// Asserts that the creating `request` names an expired session and starts nothing.
async fn assert_session_id_expired(
    executor: &TestWorkerExecutor,
    request: CreateStreamSessionRequest,
) -> anyhow::Result<()> {
    let result = executor
        .client
        .clone()
        .create_stream_session(request)
        .await?
        .into_inner()
        .result;
    // The executor reports the reason of an invalid request only as text.
    assert!(
        matches!(
            &result,
            Some(create_stream_session_response::Result::Failure(failure))
                if matches!(
                    &failure.error,
                    Some(golem_api_grpc::proto::golem::worker::v1::worker_execution_error::Error::InvalidRequest(error))
                        if error.details.starts_with("IdempotencyKeyExpired:")
                )
        ),
        "a creating request reused the ID of an expired session: {result:?}"
    );
    Ok(())
}

/// Two export forks of one session at the same offset race for the one fork that the session
/// admits: exactly one succeeds and the other conflicts.
#[test]
#[timeout("120s")]
async fn concurrent_export_forks_of_one_offset_admit_exactly_one(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        component,
        local_resume(WorkerServiceOptions::default()).await?,
    )
    .await?;
    let source = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "export-fork-concurrent"),
        )
        .await?;
    let slot = SlotSession {
        agent: source.agent_id,
        environment_id: component.environment_id,
        session: Uuid::new_v4().to_string(),
    };
    create_session(&executor, slot.create(&executor, &component, None)?).await?;
    within(
        READY_TIMEOUT,
        format!("the session of {} to become ready", source.agent_id),
        read_success(
            &executor,
            ReadStreamSlotRequest {
                max_bytes: 0,
                ..slot.read(StreamSlotReadAdmission::WaitReady)
            },
        ),
    )
    .await??;
    let accepted = executor
        .client
        .clone()
        .append_to_stream_slot(slot.append("concurrent", 0)?)
        .await?
        .into_inner();
    assert!(matches!(
        accepted.result,
        Some(append_to_stream_slot_response::Result::Accepted(_))
    ));
    let left = slot.fork(fresh_fork_target(&source).agent_id);
    let right = slot.fork(fresh_fork_target(&source).agent_id);
    let (left, right) = tokio::join!(fork_slot(&executor, left), fork_slot(&executor, right));
    let results = [left?, right?];
    assert_eq!(
        results
            .iter()
            .filter(|response| matches!(
                response.result,
                Some(fork_stream_slot_response::Result::Success(_))
            ))
            .count(),
        1,
        "{results:?}"
    );
    assert_eq!(
        results
            .iter()
            .filter(|response| rejected_for(response, Reason::Conflict))
            .count(),
        1,
        "{results:?}"
    );
    Ok(())
}

/// The reads of one output slot of an ended invocation that await its outcome.
struct OutcomeReads {
    /// The read from the start of the stream.
    page: ReadStreamSlotSuccess,
    /// The read after the last item of `page`.
    end: ReadStreamSlotSuccess,
}

/// Runs `method` with `input` in a session, and reads its output slot `output` twice after the
/// invocation ended.
async fn read_after_invocation(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    method: &str,
    input: TypedSchemaValue,
    output: &str,
) -> anyhow::Result<OutcomeReads> {
    let agent = executor
        .start_agent(&component.id, agent_key!("DurableStreamAgent", method))
        .await?;
    let slot = SlotSession {
        agent: agent.agent_id,
        environment_id: component.environment_id,
        session: Uuid::new_v4().to_string(),
    };
    let mut start = executor
        .invocation(component, method)
        .on_agent(&agent)
        .idempotency_key(&IdempotencyKey::new(slot.session.clone()))
        .input(input)?
        .build()?;
    start.auth_ctx = Some(AuthCtx::System.into());
    start.attempt_id = Some(Uuid::new_v4().into());
    let created = create_session(
        executor,
        CreateStreamSessionRequest {
            invocation: Some(start),
            ..slot.create(executor, component, None)?
        },
    )
    .await?;
    let read_from = |from_offset: Vec<u8>| ReadStreamSlotRequest {
        slot: output.into(),
        expected_method: method.into(),
        invocation_key: created.invocation_key,
        from_offset,
        max_items: 100,
        wait_millis: 1_000,
        await_outcome: true,
        ..slot.read(StreamSlotReadAdmission::Continuation)
    };
    within(READY_TIMEOUT, "the invocation to end", async {
        let mut offset = Vec::new();
        loop {
            let read = read_success(executor, read_from(offset)).await?;
            if read.outcome.is_some() {
                return anyhow::Ok(());
            }
            offset = read.next_offset;
        }
    })
    .await??;
    let page = read_success(executor, read_from(Vec::new())).await?;
    let end = read_success(executor, read_from(page.next_offset.clone())).await?;
    Ok(OutcomeReads { page, end })
}

/// Checks that `page` has all `items` of the closed stream and nothing about how it ended. The
/// items and the end can each be as large as an item may be, so one message may not hold both.
fn assert_page_without_end(page: &ReadStreamSlotSuccess, items: usize) {
    assert_eq!(page.items.len(), items);
    assert!(page.closed && page.up_to_date);
    assert_eq!(page.terminal, None);
    assert_eq!(page.outcome, None);
    assert_eq!(page.value_parts, None);
}

#[test]
#[timeout("120s")]
async fn an_outcome_read_returns_the_value_parts_after_the_last_item(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, component).await?;
    let input = data_value!(3u32, 0u64);
    let OutcomeReads { page, end } =
        read_after_invocation(&executor, &component, "sse_report", input, "items").await?;

    assert_page_without_end(&page, 3);
    assert_eq!(end.items, vec![]);
    let parts = TypedSchemaValue::try_from(end.value_parts.expect("the result has other fields"))
        .map_err(anyhow::Error::msg)?;
    assert_eq!(
        parts.value(),
        &SchemaValue::Record {
            fields: vec![SchemaValue::String("reporter".into()), SchemaValue::U32(3)],
        }
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn an_outcome_read_returns_a_declared_failure_after_the_last_item(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, component).await?;
    let input = data_value!(3u32);
    let OutcomeReads { page, end } =
        read_after_invocation(&executor, &component, "sse_failing", input, "$result").await?;

    assert_page_without_end(&page, 3);
    assert_eq!(end.items, vec![]);
    let terminal = StreamTerminal::try_from(end.terminal.expect("the stream failed"))
        .map_err(anyhow::Error::msg)?;
    let StreamTerminal::Failed(StreamError::Failed(failure)) = terminal else {
        panic!("{terminal:?}");
    };
    assert_eq!(failure.value(), &SchemaValue::String("out of paper".into()));
    Ok(())
}

#[test]
#[timeout("120s")]
async fn an_outcome_read_of_a_failed_stream_returns_no_value_parts(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, component).await?;
    let input = data_value!(3u32, 4u32);
    let OutcomeReads { page, end } =
        read_after_invocation(&executor, &component, "sse_failing_report", input, "items").await?;

    assert_page_without_end(&page, 3);
    let outcome = end.outcome.and_then(|outcome| outcome.outcome);
    assert!(
        matches!(outcome, Some(Outcome::Completed(_))),
        "the method itself succeeds: {outcome:?}"
    );
    let terminal = StreamTerminal::try_from(end.terminal.expect("the stream failed"))
        .map_err(anyhow::Error::msg)?;
    assert!(
        matches!(terminal, StreamTerminal::Failed(StreamError::Failed(_))),
        "{terminal:?}"
    );
    assert_eq!(end.value_parts, None);
    Ok(())
}

/// A pending durable-stream session stays readable after its agent is loaded again with the oplog
/// split between the archive, which holds the prefix, and the primary oplog, which holds the rest.
#[test]
#[timeout("120s")]
async fn stream_slot_reads_after_reload_with_archived_oplog_prefix(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // Commits move the oplog to the compressed archive at level 1 once 32 entries are pending,
    // after the session is created and read.
    let oplog_config = OplogConfig {
        indexed_storage_layers: 2,
        blob_storage_layers: 0,
        entry_count_limit: 32,
        ..Default::default()
    };
    let context = TestContext::new(last_unique_id);
    let executor = start_with_oplog_config(deps, &context, Some(oplog_config)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, component)
        .store()
        .await?;
    let source = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "archived-oplog-prefix"),
        )
        .await?;
    let slot = SlotSession {
        agent: source.agent_id,
        environment_id: component.environment_id,
        session: Uuid::new_v4().to_string(),
    };
    create_session(
        &executor,
        slot.create(
            &executor,
            &component,
            Some(ExpiryKind::TtlSeconds(LONG_TTL_SECONDS)),
        )?,
    )
    .await?;
    // The `echo` invocation prepares the session after it is created, and only a `WaitReady` read
    // waits for that preparation.
    let head = read_success(&executor, slot.read(StreamSlotReadAdmission::WaitReady)).await?;
    assert!(head.writable, "the pending session accepts external writes");
    assert!(
        archived_oplog_chunks(deps, &context, &source, 1)
            .await?
            .is_empty(),
        "the session is read first while its whole oplog is in the primary oplog"
    );

    let mut sequence = 0;
    let mut append = async |executor: &TestWorkerExecutor| -> anyhow::Result<()> {
        let response = executor
            .client
            .clone()
            .append_to_stream_slot(slot.append(&format!("change-{sequence}"), sequence)?)
            .await?
            .into_inner();
        let Some(append_to_stream_slot_response::Result::Accepted(_)) = response.result else {
            anyhow::bail!("{response:?}");
        };
        sequence += 1;
        Ok(())
    };

    // Append until a commit moves the oplog prefix to the archive and drops it from the primary
    // oplog, then append once more, so the primary oplog holds the suffix after the archive.
    let deadline = tokio::time::Instant::now() + ARCHIVE_DEADLINE;
    loop {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the oplog of {source} was not archived"
        );
        append(&executor).await?;
        let archived = archived_oplog_chunks(deps, &context, &source, 1)
            .await?
            .iter()
            .map(|(last_index, _)| *last_index)
            .max();
        let Some(archived) = archived else {
            continue;
        };
        let last = executor.get_oplog_last_index(&source).await?;
        let primary = agent_oplog_length(deps, &context, &source).await?;
        if primary > 0 && archived > 1 && primary == last - archived {
            break;
        }
        tokio::time::sleep(ARCHIVE_POLL).await;
    }
    let last = executor.get_oplog_last_index(&source).await?;
    let public_oplog = executor.get_oplog(&source, OplogIndex::INITIAL).await?;
    assert_eq!(
        public_oplog
            .iter()
            .map(|entry| u64::from(entry.oplog_index))
            .collect::<Vec<_>>(),
        (1..=last).collect::<Vec<_>>(),
        "the public oplog reads the archive and the primary oplog as one contiguous history"
    );

    // Load the agent again, as a restart or a shard reassignment does.
    let executor = executor.restart(Teardown::Drop).await?;
    let head = read_success(&executor, slot.read(StreamSlotReadAdmission::Head)).await?;
    assert!(
        head.writable,
        "the reloaded session still accepts external writes"
    );
    append(&executor).await?;
    Ok(())
}

#[test]
#[timeout("60s")]
async fn sliding_expiry_refreshes_are_coalesced(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        component,
        local_resume(WorkerServiceOptions::default()).await?,
    )
    .await?;
    let source = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "expiry-refresh-coalescing"),
        )
        .await?;
    let slot = SlotSession {
        agent: source.agent_id,
        environment_id: component.environment_id,
        session: Uuid::new_v4().to_string(),
    };
    let created = create_session(
        &executor,
        slot.create(
            &executor,
            &component,
            Some(ExpiryKind::TtlSeconds(SLIDING_TTL_SECONDS)),
        )?,
    )
    .await?;
    let initial_deadline = created.expiry_deadline_millis.unwrap();
    let session_key: InvocationId = created.invocation_key.unwrap().into();

    tokio::time::sleep(PAST_MIN_EXTENSION).await;
    for request in [
        slot.read(StreamSlotReadAdmission::Head),
        ReadStreamSlotRequest {
            invocation_key: created.invocation_key,
            ..slot.read(StreamSlotReadAdmission::Continuation)
        },
    ] {
        let response = read_success(&executor, request).await?;
        assert_eq!(response.expiry_deadline_millis, Some(initial_deadline));
    }

    // A touching read decided on another invocation finds nothing and refreshes nothing.
    let stale = slot.touching_read(Some(Uuid::new_v4().into()));
    assert!(matches!(
        read_slot(&executor, stale).await?,
        read_stream_slot_response::Result::NotFound(_)
    ));
    let head = read_success(&executor, slot.read(StreamSlotReadAdmission::Head)).await?;
    assert_eq!(
        head.expiry_deadline_millis,
        Some(initial_deadline),
        "a touching read of another invocation must not refresh the session"
    );

    let touched = read_success(&executor, slot.touching_read(created.invocation_key)).await?;
    let touched_deadline = touched.expiry_deadline_millis.unwrap();
    assert!(touched_deadline > initial_deadline);
    let suppressed = read_success(&executor, slot.touching_read(created.invocation_key)).await?;
    assert_eq!(suppressed.expiry_deadline_millis, Some(touched_deadline));

    let append = slot.append("refresh", 0)?;
    tokio::time::sleep(PAST_MIN_EXTENSION).await;
    let accepted = executor
        .client
        .clone()
        .append_to_stream_slot(append.clone())
        .await?
        .into_inner();
    assert!(matches!(
        accepted.result,
        Some(append_to_stream_slot_response::Result::Accepted(_))
    ));
    let accepted_deadline = accepted.expiry_deadline_millis.unwrap();
    assert!(accepted_deadline > touched_deadline);

    tokio::time::sleep(PAST_MIN_EXTENSION).await;
    let duplicate = executor
        .client
        .clone()
        .append_to_stream_slot(append)
        .await?
        .into_inner();
    assert!(matches!(
        duplicate.result,
        Some(append_to_stream_slot_response::Result::Duplicate(_))
    ));
    assert!(duplicate.expiry_deadline_millis.unwrap() > accepted_deadline);
    let refresh_count = executor
        .get_oplog(&source, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::StreamSession(session)
            if matches!(
                StreamSessionRecord::from_value(session.record.value()).unwrap(),
                StreamSessionRecord::ExpiryRefreshed(ref record)
                    if record.session_key == session_key
            ))
        })
        .count();
    assert_eq!(refresh_count, 3);
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

#[test]
#[timeout("120s")]
async fn guest_fork_retries_same_child_after_crash_before_caller_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let checkpoint = Arc::new(tokio::sync::Notify::new());
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        host_api_tests,
        local_resume(WorkerServiceOptions::default().hold_after_resume(checkpoint.clone())).await?,
    )
    .await?;
    let source = agent_key!("GolemHostApi", "fork-crash");
    let source_id = executor.start_agent(&component.id, source.clone()).await?;
    let key = IdempotencyKey::fresh();
    // The account that starts the forking invocation, also on its retry.
    let account = callers::account(AccountId::new());
    let mut invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let source = source.clone();
        let key = key.clone();
        let account = account.clone();
        async move {
            executor
                .invoke_and_await_agent_impl(
                    &component,
                    &source,
                    Some(&key),
                    Some(account),
                    "self_fork_result",
                    data_value!(),
                )
                .await
        }
    });
    within(CALL_TIMEOUT, "the fork to reach the resume checkpoint", async {
        tokio::select! {
            _ = checkpoint.notified() => anyhow::Ok(()),
            result = &mut invocation => Err(anyhow::anyhow!("fork returned before checkpoint: {result:?}")),
        }
    })
    .await??;
    let before = agents_of_type(&executor, &component).await?;
    assert!(before.cursor.is_none());
    assert_eq!(before.agents.len(), 2);
    let child = before
        .agents
        .iter()
        .find(|agent| agent.agent_id != source_id.agent_id)
        .unwrap()
        .agent_id;
    let executor = executor
        .abort_and_restart(invocation, Teardown::Shutdown)
        .await?;

    let result = executor
        .invoke_and_await_agent_impl(
            &component,
            &source,
            Some(&key),
            Some(account.clone()),
            "self_fork_result",
            data_value!(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(result, Ok("original".to_string()));
    let after = agents_of_type(&executor, &component).await?;
    assert!(after.cursor.is_none());
    assert_eq!(
        after.agents.len(),
        2,
        "recovery must not create a second child"
    );
    assert!(after.agents.iter().any(|agent| agent.agent_id == child));
    let child_oplog = executor.stored_oplog(&child).await;
    let child_requests = child_oplog.create_requests();
    assert_eq!(child_requests.len(), 1);
    assert_eq!(child_requests[0].kind, CreateRequestKind::Fork);
    assert_eq!(child_requests[0].idempotency_key, None);
    let source_fingerprint = executor.get_worker_metadata(&source_id).await?.fingerprint;
    assert_eq!(
        child_requests[0].caller,
        fork_caller(&source_id, &source, source_fingerprint, account),
        "the child records the account that started the fork and the forking agent"
    );
    let result = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &source,
            "self_fork_result",
            data_value!(),
        )
        .await?;
    assert_eq!(result, Ok("original".to_string()));
    let fresh = agents_of_type(&executor, &component).await?;
    assert_eq!(
        fresh.agents.len(),
        3,
        "a fresh logical call must create a distinct child"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn fork_agent_records_the_account_and_the_forking_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        local_resume(WorkerServiceOptions::default().component_owner(context.account_id)).await?,
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let source = agent_key!("GolemHostApi", "fork-agent-source");
    let source_id = executor.start_agent(&component.id, source.clone()).await?;
    let cut = executor.stored_oplog(&source_id.agent_id).await.len() as u64;
    // The account calls the guest function that calls `fork-agent` on the source agent.
    let account = callers::account(AccountId::new());
    let result = executor
        .invoke_and_await_agent_impl(
            &component,
            &source,
            None,
            Some(account.clone()),
            "fork_agent_result",
            data_value!(source_id.agent_id, cut),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(result, Ok(()));

    // The fork gets a new agent ID, so the child is the other agent of the type.
    let page = agents_of_type(&executor, &component).await?;
    assert!(page.cursor.is_none());
    assert_eq!(page.agents.len(), 2);
    let child = page
        .agents
        .iter()
        .find(|agent| agent.agent_id != source_id.agent_id)
        .unwrap()
        .agent_id;
    let child_oplog = executor.stored_oplog(&child).await;
    let child_requests = child_oplog.create_requests();
    assert_eq!(child_requests.len(), 1);
    assert_eq!(child_requests[0].kind, CreateRequestKind::Fork);
    let source_fingerprint = executor.get_worker_metadata(&source_id).await?.fingerprint;
    assert_eq!(
        child_requests[0].caller,
        fork_caller(&source_id, &source, source_fingerprint, account),
        "the forked agent records the account as original caller and the forking agent as immediate"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn guest_fork_same_key_on_unkeyed_siblings_creates_distinct_children(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        host_api_tests,
        local_resume(WorkerServiceOptions::default()).await?,
    )
    .await?;
    let key = IdempotencyKey::new("same-key-for-two-independent-agents".into());
    for _ in 0..2 {
        let source = crate::agent::create_unkeyed_agent(
            &executor,
            &component,
            &agent_key!("GolemHostApi", "siblings"),
        )
        .await?;
        let result = crate::agent::invoke_and_await_agent_by_id(
            &executor,
            &component,
            &source,
            Some(&key),
            "self_fork_result",
            data_value!(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
        assert_eq!(result, Ok("original".to_string()));
    }
    let page = agents_of_type(&executor, &component).await?;
    assert!(page.cursor.is_none());
    assert_eq!(page.agents.len(), 4);
    Ok(())
}

#[test]
#[timeout("180s")]
async fn a_rejected_export_fork_copies_no_snapshot_and_two_attempts_of_one_export_fork_copy_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The executor keeps filesystem snapshots in a test store. A fork that its byte budget
    // rejects copies no snapshot. The store holds the copy of the first of two attempts of one
    // request, so the second attempt waits for it, then finds the published target.
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_with_local_resume_and(
            deps,
            &context,
            TestExecutorOverrides {
                filesystem_snapshot_store: Some((
                    store.clone(),
                    FilesystemSnapshotUploadConfig::default(),
                )),
                ..TestExecutorOverrides::configured(|config| {
                    config.oplog.default_snapshotting =
                        SnapshotPolicy::EveryNInvocation { count: 1 };
                })
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, component)
            .store()
            .await?;
        let source = executor
            .start_agent(
                &component.id,
                agent_key!("DurableStreamAgent", "export-fork-snapshots"),
            )
            .await?;
        let target = fresh_fork_target(&source).agent_id;
        let slot = SlotSession {
            agent: source.agent_id,
            environment_id: component.environment_id,
            session: Uuid::new_v4().to_string(),
        };
        create_session(
            &executor,
            slot.create(
                &executor,
                &component,
                Some(ExpiryKind::TtlSeconds(LONG_TTL_SECONDS)),
            )?,
        )
        .await?;
        let request = ForkStreamSlotRequest {
            initial_content: br#"["fork-initial"]"#.to_vec(),
            ..slot.fork(target)
        };
        let too_large = ForkStreamSlotRequest {
            max_copied_bytes: 0,
            ..request.clone()
        };

        let rejected = fork_slot(&executor, too_large).await?;
        let copies_after_the_rejection = store.copy_count();
        let held = store.hold_next_copy();
        let fork = || fork_slot(&executor, request.clone());
        let (first, second, ()) = tokio::join!(fork(), fork(), async move {
            let polls = futures::StreamExt::then(
                futures::StreamExt::take(futures::stream::repeat(()), HELD_COPY_POLLS),
                |()| async {
                    tokio::time::sleep(HELD_COPY_POLL).await;
                    held.name().is_some()
                },
            );
            futures::StreamExt::any(polls, |started| async move { started }).await;
            tokio::time::sleep(SECOND_ATTEMPT_GRACE).await;
            held.release();
        });
        let succeeded = |response: anyhow::Result<ForkStreamSlotResponse>| {
            matches!(
                response.map(|response| response.result),
                Ok(Some(fork_stream_slot_response::Result::Success(_)))
            )
        };

        assert!(rejected_for(&rejected, Reason::TooLarge), "{rejected:?}");
        assert_eq!(
            (
                copies_after_the_rejection,
                succeeded(first),
                succeeded(second),
                store.copy_count()
            ),
            (0, true, true, 1)
        );
        Ok(())
    })
    .await
}

/// A fork of a keyed agent gets its own ID and no key: its metadata names no key, an upsert of the
/// source's key reaches the source and never the fork, and the two count apart from the fork.
#[test]
#[timeout("120s")]
async fn a_fork_of_a_keyed_agent_has_no_key_and_an_upsert_of_the_key_never_selects_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_counters,
        local_resume(WorkerServiceOptions::default()).await?,
    )
    .await?;
    let key = agent_key!("Counter", "fork-source");
    let source = executor.start_agent(&component.id, key.clone()).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u32>(&component, &key, "increment", data_value!())
            .await?,
        1
    );

    let cutoff = executor.oplog_max_index(&source).await?;
    let fork = executor.fork_worker(&source, cutoff).await?;
    assert_ne!(fork, source);
    assert_eq!(fork.agent_id.type_tag(), source.agent_id.type_tag());
    let source_metadata = executor.get_worker_metadata(&source).await?;
    let fork_metadata = executor.get_worker_metadata(&fork).await?;
    assert!(source_metadata.canonical_key.is_some());
    assert_eq!(fork_metadata.canonical_key, None);
    assert_eq!(source_metadata.origin, AgentOrigin::Keyed);
    assert_eq!(fork_metadata.origin, AgentOrigin::Forked);
    let unkeyed = executor
        .create_unkeyed_agent(&component.id, None, key.clone(), HashMap::new())
        .await?;
    assert_eq!(
        executor.get_worker_metadata(&unkeyed).await?.origin,
        AgentOrigin::Created
    );
    assert_ne!(
        executor.agent_fingerprint(&fork.agent_id).await?,
        executor.agent_fingerprint(&source.agent_id).await?
    );

    // The source counts 2 and 3 by key; the fork, which copied the count 1, counts 2 by ID.
    assert_eq!(
        executor.start_agent(&component.id, key.clone()).await?,
        source
    );
    for expected in [2, 3] {
        assert_eq!(
            executor
                .invoke_and_await_typed::<u32>(&component, &key, "increment", data_value!())
                .await?,
            expected
        );
    }
    assert_eq!(
        crate::agent::invoke_and_await_agent_by_id(
            &executor,
            &component,
            &fork,
            None,
            "increment",
            data_value!(),
        )
        .await?
        .into_typed::<u32>()?,
        2
    );
    assert_eq!(executor.start_agent(&component.id, key).await?, source);
    Ok(())
}

async fn wait_session_ready(
    executor: &TestWorkerExecutor,
    slot: &SlotSession,
) -> anyhow::Result<()> {
    let response = within(
        READY_TIMEOUT,
        format!("the session {} to become ready", slot.session),
        executor
            .client
            .clone()
            .read_stream_slot(ReadStreamSlotRequest {
                max_bytes: 0,
                ..slot.read(StreamSlotReadAdmission::WaitReady)
            }),
    )
    .await??
    .into_inner()
    .message()
    .await?
    .unwrap();
    let Some(read_stream_slot_response::Result::Success(ready)) = response.result else {
        anyhow::bail!("{response:?}");
    };
    assert!(!ready.queued);
    Ok(())
}

async fn wait_session_expired(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    key: InvocationId,
) -> anyhow::Result<()> {
    executor
        .wait_for_oplog(
            agent,
            SETTLE_TIMEOUT,
            "the expiry to be committed",
            |oplog| {
                oplog.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::StreamSession(session)
                    if matches!(
                        StreamSessionRecord::from_value(session.record.value()),
                        Ok(StreamSessionRecord::Expired(ref record)) if record.session_key == key
                    ))
                })
            },
        )
        .await?;
    Ok(())
}

/// The expiry of a public session whose invocation already started cancels the session's
/// streams.
#[test]
#[timeout("120s")]
async fn expiry_after_start_cancels_session_streams(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        component,
        local_resume(WorkerServiceOptions::default().lose_resume_response()).await?,
    )
    .await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "expiry-after-start"),
        )
        .await?;
    let slot = SlotSession {
        agent: agent.agent_id,
        environment_id: component.environment_id,
        session: Uuid::new_v4().to_string(),
    };
    let created = create_session(
        &executor,
        slot.create(
            &executor,
            &component,
            Some(ExpiryKind::TtlSeconds(EXPIRY_AFTER_START_TTL_SECONDS)),
        )?,
    )
    .await?;
    let key: InvocationId = created.invocation_key.unwrap().into();
    wait_session_ready(&executor, &slot).await?;
    wait_session_expired(&executor, &agent, key).await?;
    let records = executor.stream_session_records(&agent).await?;
    assert!(records.iter().any(|record| {
        matches!(record, StreamSessionRecord::Prepared(record) if record.session_key == key)
    }));
    assert!(
        records.iter().any(|record| {
            matches!(record, StreamSessionRecord::ConsumerCancelIntent(record)
                if record.consumer_invocation == key)
        }),
        "the expiry of a started session did not cancel its input stream"
    );
    Ok(())
}

/// A slot delete decided on another invocation, as when the agent was re-created after the
/// decision, or on the other slot direction changes nothing. One decided on the session's
/// invocation and the slot's direction tombstones the slot once.
#[test]
#[timeout("120s")]
async fn only_a_slot_delete_decided_on_the_session_invocation_and_direction_applies(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        component,
        local_resume(WorkerServiceOptions::default()).await?,
    )
    .await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "decided-slot-delete"),
        )
        .await?;
    let slot = SlotSession {
        agent: agent.agent_id,
        environment_id: component.environment_id,
        session: Uuid::new_v4().to_string(),
    };
    let created = create_session(&executor, slot.create(&executor, &component, None)?).await?;
    wait_session_ready(&executor, &slot).await?;

    let control = async |name: Option<&str>,
                         decided: Option<golem_schema::proto::golem::common::Uuid>,
                         writable: Option<bool>| {
        let response = executor
            .client
            .clone()
            .control_durable_stream_attachment(DurableStreamAttachmentControlRequest {
                producer_agent_id: Some(agent.agent_id.into()),
                producer_environment_id: Some(component.environment_id.into()),
                auth_ctx: Some(AuthCtx::System.into()),
                export_control: Some(ExportStreamControl {
                    session: slot.session.clone(),
                    slot: name.map(Into::into),
                    expected_method: "echo".into(),
                    route_scope: ROUTE_SCOPE.into(),
                    caller: Some(executor.requester().into()),
                    invocation_key: decided,
                    slot_writable: writable,
                }),
                ..Default::default()
            })
            .await?
            .into_inner();
        response
            .result
            .ok_or_else(|| anyhow::anyhow!("empty control response"))
    };
    let delete = async |decided: Option<golem_schema::proto::golem::common::Uuid>,
                        writable: bool| {
        match control(Some("input"), decided, Some(writable)).await? {
            ControlResult::ExportResult(result) => Ok(ExportStreamControlResult::try_from(result)?),
            other => anyhow::bail!("{other:?}"),
        }
    };
    let tombstones = async || -> anyhow::Result<usize> {
        Ok(executor
            .stream_session_records(&agent)
            .await?
            .iter()
            .filter(|record| matches!(record, StreamSessionRecord::Tombstoned(_)))
            .count())
    };

    assert_eq!(
        delete(Some(Uuid::new_v4().into()), true).await?,
        ExportStreamControlResult::NotFound
    );
    assert_eq!(
        delete(created.invocation_key, false).await?,
        ExportStreamControlResult::NotFound
    );
    // A slot delete that names only a part of its decision would skip a check, and a session
    // control has no slot for one.
    for (name, decided, writable) in [
        (Some("input"), None, Some(true)),
        (Some("input"), created.invocation_key, None),
        (Some("input"), None, None),
        (None, created.invocation_key, None),
        (None, None, Some(true)),
    ] {
        let result = control(name, decided, writable).await?;
        assert!(
            matches!(
                &result,
                ControlResult::Failure(WorkerExecutionError {
                    error: Some(worker_execution_error::Error::InvalidRequest(_)),
                })
            ),
            "{name:?} {decided:?} {writable:?}: {result:?}"
        );
    }
    assert_eq!(tombstones().await?, 0);
    assert_eq!(
        delete(created.invocation_key, true).await?,
        ExportStreamControlResult::Applied
    );
    assert_eq!(
        delete(created.invocation_key, true).await?,
        ExportStreamControlResult::Gone
    );
    assert_eq!(tombstones().await?, 1);
    Ok(())
}

/// Delivers the expiry of one session again after its first delivery was applied and
/// acknowledged: once with the same deadline and once with a deadline that is not due.
#[derive(Debug, Default)]
struct RedeliverExpiry {
    deliveries: Mutex<ExpiryDeliveries>,
    redelivered: Notify,
}

#[derive(Debug, Default)]
struct ExpiryDeliveries {
    first: Option<(ScheduleId, ShardId, ScheduledAction)>,
    /// The repeated deliveries that the scheduler has not acknowledged.
    repeated: Vec<ScheduleId>,
}

#[async_trait]
impl SchedulerStorageDecorator for RedeliverExpiry {
    async fn insert(
        &self,
        inner: &InnerSchedulerStorage,
        id: ScheduleId,
        due: jiff::Timestamp,
        shard: ShardId,
        action: &[u8],
    ) -> Result<(), SchedulerStorageError> {
        let decoded = deserialize::<ScheduledAction>(action).unwrap();
        if matches!(decoded, ScheduledAction::ExpireDurableStreamSession { .. }) {
            let mut deliveries = self.deliveries.lock().unwrap();
            deliveries.first.get_or_insert((id, shard, decoded));
        }
        inner.insert(id, due, shard, action).await
    }

    async fn ack(
        &self,
        inner: &InnerSchedulerStorage,
        id: &ScheduleId,
        lease_owner: Uuid,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        let acknowledged = inner.ack(id, lease_owner, now).await?;
        let first = {
            let mut deliveries = self.deliveries.lock().unwrap();
            if let Some(position) = deliveries.repeated.iter().position(|other| other == id) {
                deliveries.repeated.remove(position);
                if deliveries.repeated.is_empty() {
                    self.redelivered.notify_one();
                }
            }
            deliveries.first.clone().filter(|(first, ..)| first == id)
        };
        if let Some((_, shard, action)) = first {
            let mut early = action.clone();
            if let ScheduledAction::ExpireDurableStreamSession {
                expected_deadline_millis,
                ..
            } = &mut early
            {
                *expected_deadline_millis += LONG_TTL_SECONDS * 1_000;
            }
            let repeated = [action, early].map(|action| (ScheduleId::fresh(), action));
            self.deliveries.lock().unwrap().repeated = repeated.iter().map(|(id, _)| *id).collect();
            for (id, action) in repeated {
                inner
                    .insert(id, now, shard, &serialize(&action).unwrap())
                    .await?;
            }
        }
        Ok(acknowledged)
    }
}

/// The scheduler can deliver an expiry more than once. A delivery after the applied one neither
/// expires the session again nor cancels its streams again.
#[test]
#[timeout("120s")]
async fn an_expiry_delivered_again_changes_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let expiry = Arc::new(RedeliverExpiry::default());
    let overrides = TestExecutorOverrides {
        wrap_scheduler_storage: Some(expiry.clone().wrap_scheduler_storage()),
        ..local_resume(WorkerServiceOptions::default()).await?
    };
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(deps, last_unique_id, component, overrides).await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "expiry-delivered-again"),
        )
        .await?;
    let slot = SlotSession {
        agent: agent.agent_id,
        environment_id: component.environment_id,
        session: Uuid::new_v4().to_string(),
    };
    let created = create_session(
        &executor,
        slot.create(
            &executor,
            &component,
            Some(ExpiryKind::TtlSeconds(EXPIRY_AFTER_START_TTL_SECONDS)),
        )?,
    )
    .await?;
    let key: InvocationId = created.invocation_key.unwrap().into();
    wait_session_ready(&executor, &slot).await?;

    within(
        SETTLE_TIMEOUT,
        "the repeated expiry deliveries to be acknowledged",
        expiry.redelivered.notified(),
    )
    .await?;

    let records = executor.stream_session_records(&agent).await?;
    let expired = records
        .iter()
        .filter(|record| {
            matches!(record, StreamSessionRecord::Expired(record) if record.session_key == key)
        })
        .count();
    assert_eq!(expired, 1, "the session expired more than once");
    let cancels = records
        .iter()
        .filter_map(|record| match record {
            StreamSessionRecord::ConsumerCancelIntent(record)
                if record.consumer_invocation == key =>
            {
                Some(&record.source)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(!cancels.is_empty(), "the expiry cancelled no stream");
    for (index, cancel) in cancels.iter().enumerate() {
        assert!(
            !cancels[..index].contains(cancel),
            "a repeated delivery cancelled a stream again: {cancel:?}"
        );
    }
    Ok(())
}

/// A head read is the lookup before the caller's access decision: it answers a due session as
/// not found and writes nothing. A touching read decided on another invocation also writes
/// nothing, while a touching read decided on the session's invocation commits the expiry.
#[test]
#[timeout("120s")]
async fn only_a_decided_read_commits_a_due_expiry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The scheduler does not run during the test, so only a read can commit the expiry.
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.scheduler.refresh_interval = Duration::from_secs(3600);
        })),
        ..local_resume(WorkerServiceOptions::default()).await?
    };
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(deps, last_unique_id, component, overrides).await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "head-read-of-due-session"),
        )
        .await?;
    let slot = SlotSession {
        agent: agent.agent_id,
        environment_id: component.environment_id,
        session: Uuid::new_v4().to_string(),
    };
    let created = create_session(
        &executor,
        slot.create(
            &executor,
            &component,
            Some(ExpiryKind::TtlSeconds(EXPIRED_TTL_SECONDS)),
        )?,
    )
    .await?;
    let key: InvocationId = created.invocation_key.unwrap().into();
    let expiry_records = |records: Vec<StreamSessionRecord>| {
        records
            .into_iter()
            .filter(|record| {
                matches!(record, StreamSessionRecord::Expired(record) if record.session_key == key)
                    || matches!(record, StreamSessionRecord::CancelRequested(record)
                        if record.session_key.idempotency_key() == &key)
            })
            .count()
    };

    for name in ["input", ""] {
        let head = read_slot(
            &executor,
            ReadStreamSlotRequest {
                slot: name.into(),
                ..slot.read(StreamSlotReadAdmission::Head)
            },
        )
        .await?;
        assert!(
            matches!(head, read_stream_slot_response::Result::NotFound(_)),
            "{name}: {head:?}"
        );
    }
    assert_eq!(
        expiry_records(executor.stream_session_records(&agent).await?),
        0
    );

    let stale = read_slot(&executor, slot.touching_read(Some(Uuid::new_v4().into()))).await?;
    assert!(
        matches!(stale, read_stream_slot_response::Result::NotFound(_)),
        "{stale:?}"
    );
    assert_eq!(
        expiry_records(executor.stream_session_records(&agent).await?),
        0,
        "a read decided on another invocation committed the expiry"
    );

    let touched = read_slot(&executor, slot.touching_read(created.invocation_key)).await?;
    assert!(
        matches!(touched, read_stream_slot_response::Result::NotFound(_)),
        "{touched:?}"
    );
    wait_session_expired(&executor, &agent, key).await?;
    Ok(())
}

/// A creation that names an agent fingerprint creates the session only on that incarnation: a
/// missing agent or another incarnation fails as not found and creates nothing.
#[test]
#[timeout("120s")]
async fn session_creation_with_an_expected_fingerprint_requires_that_incarnation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        component,
        local_resume(WorkerServiceOptions::default()).await?,
    )
    .await?;
    let refused = |request: CreateStreamSessionRequest| {
        let executor = &executor;
        async move {
            let result = executor
                .client
                .clone()
                .create_stream_session(request)
                .await?
                .into_inner()
                .result;
            anyhow::ensure!(
                matches!(
                    result,
                    Some(create_stream_session_response::Result::Failure(_))
                ) && format!("{result:?}").contains("AgentNotFound"),
                "{result:?}"
            );
            Ok(())
        }
    };
    let with_fingerprint = |mut request: CreateStreamSessionRequest, fingerprint: Uuid| {
        request
            .invocation
            .as_mut()
            .unwrap()
            .expected_callee_fingerprint = Some(fingerprint.into());
        request
    };

    let missing = executor.keyed_agent_id(
        component.environment_id,
        &agent_key!("DurableStreamAgent", "expected-fingerprint-missing"),
    )?;
    let slot = SlotSession {
        agent: missing.agent_id,
        environment_id: component.environment_id,
        session: Uuid::new_v4().to_string(),
    };
    refused(with_fingerprint(
        slot.create(&executor, &component, None)?,
        Uuid::new_v4(),
    ))
    .await?;
    assert_eq!(executor.get_worker_metadata_opt(&missing).await?, None);

    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "expected-fingerprint-existing"),
        )
        .await?;
    let fingerprint = executor.get_worker_metadata(&agent).await?.fingerprint;
    let slot = SlotSession {
        agent: agent.agent_id,
        environment_id: component.environment_id,
        session: Uuid::new_v4().to_string(),
    };
    refused(with_fingerprint(
        slot.create(&executor, &component, None)?,
        Uuid::new_v4(),
    ))
    .await?;
    assert!(executor.stream_session_records(&agent).await?.is_empty());

    create_session(
        &executor,
        with_fingerprint(slot.create(&executor, &component, None)?, fingerprint.0),
    )
    .await?;
    assert!(!executor.stream_session_records(&agent).await?.is_empty());
    Ok(())
}

/// A worker service that loses the answer of a creation sends the same request again, also to an
/// executor that restarted. The answer is the one of the creation, and only another request gets a
/// replay.
#[test]
#[timeout("120s")]
async fn a_repeat_of_the_creating_request_is_not_a_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, component).await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "repeated-creation"),
        )
        .await?;
    let slot = SlotSession {
        agent: agent.agent_id,
        environment_id: component.environment_id,
        session: Uuid::new_v4().to_string(),
    };
    let expiry = Some(ExpiryKind::TtlSeconds(LONG_TTL_SECONDS));
    let request = slot.create(&executor, &component, expiry)?;
    let other_request = slot.create(&executor, &component, expiry)?;

    let created = create_session(&executor, request.clone()).await?;
    let repeated = create_session(&executor, request.clone()).await?;
    let executor = executor.restart(Teardown::Drop).await?;
    let repeated_after_restart = create_session(&executor, request).await?;
    let other = create_session(&executor, other_request).await?;

    assert!(!created.replayed);
    assert!(!repeated.replayed);
    assert!(!repeated_after_restart.replayed);
    assert!(other.replayed);
    for answer in [&repeated, &repeated_after_restart, &other] {
        assert_eq!(answer.invocation_key, created.invocation_key);
        assert_eq!(
            answer.expiry_deadline_millis,
            created.expiry_deadline_millis
        );
    }
    Ok(())
}

/// A session that expires while its invocation is queued never starts: once the agent is free,
/// it cancels the pending invocation.
#[test]
#[timeout("120s")]
async fn expired_queued_session_is_cancelled_without_starting(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        component,
        local_resume(WorkerServiceOptions::default().lose_resume_response()).await?,
    )
    .await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "expiry-while-queued"),
        )
        .await?;
    let busy = SlotSession {
        agent: agent.agent_id,
        environment_id: component.environment_id,
        session: Uuid::new_v4().to_string(),
    };
    let busy_created = create_session(
        &executor,
        busy.create(
            &executor,
            &component,
            Some(ExpiryKind::TtlSeconds(LONG_TTL_SECONDS)),
        )?,
    )
    .await?;
    let busy_key: InvocationId = busy_created.invocation_key.unwrap().into();
    wait_session_ready(&executor, &busy).await?;
    let queued = SlotSession {
        session: Uuid::new_v4().to_string(),
        ..busy.clone()
    };
    let queued_created = create_session(
        &executor,
        queued.create(
            &executor,
            &component,
            Some(ExpiryKind::TtlSeconds(EXPIRED_TTL_SECONDS)),
        )?,
    )
    .await?;
    let queued_key: InvocationId = queued_created.invocation_key.unwrap().into();
    wait_session_expired(&executor, &agent, queued_key).await?;
    // Close the input of the busy session, so its `echo` ends and the agent is free.
    let closed = executor
        .client
        .clone()
        .append_to_stream_slot(AppendToStreamSlotRequest {
            route_scope: ROUTE_SCOPE.into(),
            agent_id: Some(busy.agent.into()),
            environment_id: Some(busy.environment_id.into()),
            auth_ctx: Some(AuthCtx::System.into()),
            session: busy.session.clone(),
            slot: "input".into(),
            expected_method: "echo".into(),
            payload: None,
            close: true,
            producer: None,
        })
        .await?
        .into_inner();
    assert!(
        matches!(
            closed.result,
            Some(append_to_stream_slot_response::Result::Accepted(_))
        ),
        "{closed:?}"
    );
    let started = |entry: &PublicOplogEntry, key: InvocationId| {
        matches!(entry, PublicOplogEntry::AgentInvocationStarted(started)
            if matches!(&started.invocation,
                PublicAgentInvocation::AgentMethodInvocation(method) if method.invocation_id == key))
    };
    executor
        .wait_for_oplog(
            &agent,
            SETTLE_TIMEOUT,
            "the agent to resolve the queued session",
            |oplog| {
                let busy_finished = oplog.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                });
                let queued_resolved = oplog.iter().any(|entry| {
                    started(&entry.entry, queued_key)
                        || matches!(&entry.entry, PublicOplogEntry::CancelPendingInvocation(cancel)
                            if cancel.invocation_id == queued_key)
                });
                busy_finished && queued_resolved
            },
        )
        .await?;
    let oplog = executor.get_oplog(&agent, OplogIndex::INITIAL).await?;
    assert!(oplog.iter().any(|entry| started(&entry.entry, busy_key)));
    assert!(
        !oplog.iter().any(|entry| started(&entry.entry, queued_key)),
        "the invocation of an expired queued session started"
    );
    assert!(oplog.iter().any(|entry| {
        matches!(&entry.entry, PublicOplogEntry::CancelPendingInvocation(cancel)
            if cancel.invocation_id == queued_key)
    }));
    Ok(())
}

/// The number of `message-NNNN` items that the `json` invocations of these tests stream.
const JSON_ITEMS: u32 = 3;

/// A read of `slot` of the invocation `key` of `method` on `agent` from the start, without a
/// session, as the worker service sends it for an A2A task.
fn invocation_read(
    agent: &OwnedAgentId,
    key: InvocationId,
    method: &str,
    slot: &str,
) -> ReadStreamSlotRequest {
    ReadStreamSlotRequest {
        agent_id: Some(agent.agent_id.into()),
        environment_id: Some(agent.environment_id.into()),
        auth_ctx: Some(AuthCtx::System.into()),
        slot: slot.into(),
        expected_method: method.into(),
        max_items: 100,
        max_bytes: MAX_READ_BYTES,
        admission: StreamSlotReadAdmission::Invocation as i32,
        invocation_key: Some(key.into()),
        ..Default::default()
    }
}

/// Runs `method` with `input` on `agent` through an invocation session, without a public
/// Durable Streams session, to its end, and returns its invocation key.
async fn run_in_invocation_session(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &OwnedAgentId,
    method: &str,
    input: golem_common::schema::TypedSchemaValue,
) -> anyhow::Result<InvocationId> {
    let fingerprint = executor.get_worker_metadata(agent).await?.fingerprint;
    let start = executor
        .invocation(component, method)
        .on_agent(agent)
        .input(input)?
        .with_request_key()
        .allow_streams()
        .fresh_attempt()
        .expect_fingerprint(fingerprint.0)
        .build()?;
    let mut session = executor.open_session(start).await?;
    let accepted = session.accepted().await?;
    let outcome = session.collect_with_output().await?;
    assert!(outcome.terminal.is_success(), "{:?}", outcome.terminal);
    Ok(accepted
        .idempotency_key
        .expect("an accepted invocation has a key")
        .into())
}

/// The values of the items of `read`.
fn item_values(read: &ReadStreamSlotSuccess) -> anyhow::Result<Vec<SchemaValue>> {
    read.items
        .iter()
        .map(|item| {
            let Some(stream_slot_item::Content::Value(bytes)) = &item.content else {
                anyhow::bail!("an item without a value: {item:?}");
            };
            SchemaValue::try_from(ProtoSchemaValue::decode(bytes.as_slice())?)
                .map_err(anyhow::Error::msg)
        })
        .collect()
}

/// The string values of the items of `read`.
fn string_items(read: &ReadStreamSlotSuccess) -> anyhow::Result<Vec<String>> {
    item_values(read)?
        .into_iter()
        .map(|value| match value {
            SchemaValue::String(value) => Ok(value),
            other => anyhow::bail!("an item that is not a string: {other:?}"),
        })
        .collect()
}

fn json_items() -> Vec<String> {
    (0..JSON_ITEMS)
        .map(|index| format!("message-{index:04}"))
        .collect()
}

#[test]
#[timeout("120s")]
async fn an_invocation_read_returns_what_a_session_read_returns(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        component,
        local_resume(WorkerServiceOptions::default()).await?,
    )
    .await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "invocation-read-matches-session-read"),
        )
        .await?;
    let slot = SlotSession {
        agent: agent.agent_id,
        environment_id: component.environment_id,
        session: Uuid::new_v4().to_string(),
    };
    let created = create_session(
        &executor,
        slot.create(
            &executor,
            &component,
            Some(ExpiryKind::TtlSeconds(LONG_TTL_SECONDS)),
        )?,
    )
    .await?;
    let key: InvocationId = created.invocation_key.unwrap().into();
    wait_session_ready(&executor, &slot).await?;
    for (sequence, value) in ["first", "second", "third"].into_iter().enumerate() {
        let appended = executor
            .client
            .clone()
            .append_to_stream_slot(slot.append(value, sequence as u64)?)
            .await?
            .into_inner();
        assert!(
            matches!(
                appended.result,
                Some(append_to_stream_slot_response::Result::Accepted(_))
            ),
            "{appended:?}"
        );
    }

    let by_session = read_success(
        &executor,
        ReadStreamSlotRequest {
            invocation_key: created.invocation_key,
            max_items: 100,
            ..slot.read(StreamSlotReadAdmission::Continuation)
        },
    )
    .await?;
    let by_invocation =
        read_success(&executor, invocation_read(&agent, key, "echo", "input")).await?;

    assert_eq!(
        string_items(&by_session)?,
        ["first", "second", "third"],
        "the session read sees every appended item"
    );
    assert_eq!(by_invocation.items, by_session.items);
    assert_eq!(by_invocation.head_offset, by_session.head_offset);
    assert_eq!(by_invocation.next_offset, by_session.next_offset);
    assert_eq!(by_invocation.closed, by_session.closed);
    assert_eq!(by_invocation.up_to_date, by_session.up_to_date);
    assert_eq!(by_invocation.stream_identity, by_session.stream_identity);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn an_invocation_read_refreshes_no_session_and_records_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        component,
        local_resume(WorkerServiceOptions::default()).await?,
    )
    .await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "invocation-read-changes-nothing"),
        )
        .await?;
    let slot = SlotSession {
        agent: agent.agent_id,
        environment_id: component.environment_id,
        session: Uuid::new_v4().to_string(),
    };
    let created = create_session(
        &executor,
        slot.create(
            &executor,
            &component,
            Some(ExpiryKind::TtlSeconds(SLIDING_TTL_SECONDS)),
        )?,
    )
    .await?;
    let key: InvocationId = created.invocation_key.unwrap().into();
    let initial_deadline = created.expiry_deadline_millis.unwrap();
    wait_session_ready(&executor, &slot).await?;
    let records_before = executor.stream_session_records(&agent).await?.len();

    // Past the coalescing window, a touching read would extend the session.
    tokio::time::sleep(PAST_MIN_EXTENSION).await;
    read_success(&executor, invocation_read(&agent, key, "echo", "input")).await?;

    let head = read_success(&executor, slot.read(StreamSlotReadAdmission::Head)).await?;
    assert_eq!(
        head.expiry_deadline_millis,
        Some(initial_deadline),
        "an invocation read must not refresh the session's sliding expiry"
    );
    assert_eq!(
        executor.stream_session_records(&agent).await?.len(),
        records_before,
        "an invocation read must record no stream session change, such as an attachment"
    );
    let touched = read_success(&executor, slot.touching_read(created.invocation_key)).await?;
    assert!(
        touched.expiry_deadline_millis.unwrap() > initial_deadline,
        "a touching read at the same time extends the session, so the check above is not vacuous"
    );
    assert!(
        executor.stream_session_records(&agent).await?.len() > records_before,
        "the extension is recorded, so the record count above can change"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn a_stream_output_started_without_a_public_session_is_readable_by_its_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, component).await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "stream-output-by-invocation"),
        )
        .await?;

    let streaming = run_in_invocation_session(
        &executor,
        &component,
        &agent,
        "json",
        data_value!(JSON_ITEMS, 0u64),
    )
    .await?;
    let plain =
        run_in_invocation_session(&executor, &component, &agent, "mark", data_value!(7u64)).await?;

    let read = read_success(
        &executor,
        invocation_read(&agent, streaming, "json", "$result"),
    )
    .await?;
    assert_eq!(string_items(&read)?, json_items());
    assert!(read.closed, "the finished invocation closed its output");
    assert!(read.up_to_date);

    // A session-path invocation without a stream output has its result as the one item of
    // `$result`, so each key reads its own invocation on the shared agent.
    let plain_read =
        read_success(&executor, invocation_read(&agent, plain, "mark", "$result")).await?;
    assert_eq!(item_values(&plain_read)?, [SchemaValue::U64(7)]);
    assert!(plain_read.closed);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn an_invocation_read_after_a_restart_returns_the_same_items_without_loading_the_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, component).await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "invocation-read-after-restart"),
        )
        .await?;
    let key = run_in_invocation_session(
        &executor,
        &component,
        &agent,
        "json",
        data_value!(JSON_ITEMS, 0u64),
    )
    .await?;
    let before = read_success(&executor, invocation_read(&agent, key, "json", "$result")).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    assert!(
        !executor.worker_is_loaded(&agent).await,
        "the restart leaves the agent unloaded"
    );
    let loads_before = executor.instance_load_count(&agent.agent_id);
    let oplog_before = agent_oplog_length(deps, &context, &agent).await?;
    let after = read_success(&executor, invocation_read(&agent, key, "json", "$result")).await?;

    // The read comes from the oplog and the stream index.
    assert_eq!(string_items(&after)?, json_items());
    assert_eq!(after.items, before.items);
    assert_eq!(after.head_offset, before.head_offset);
    assert!(after.closed);

    // The read does not start the agent.
    assert_eq!(executor.instance_load_count(&agent.agent_id), loads_before);
    assert!(!executor.worker_is_loaded(&agent).await);
    assert_eq!(
        agent_oplog_length(deps, &context, &agent).await?,
        oplog_before,
        "the read writes nothing to the agent's oplog"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn an_invocation_read_finds_only_its_own_slot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, component).await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "invocation-read-misses"),
        )
        .await?;
    let key = run_in_invocation_session(
        &executor,
        &component,
        &agent,
        "json",
        data_value!(JSON_ITEMS, 0u64),
    )
    .await?;

    for (what, request) in [
        (
            "an unknown invocation",
            invocation_read(&agent, InvocationId(Uuid::new_v4()), "json", "$result"),
        ),
        (
            "another slot of the invocation",
            invocation_read(&agent, key, "json", "input"),
        ),
        (
            "the invocation as another method",
            invocation_read(&agent, key, "bytes", "$result"),
        ),
    ] {
        let read = read_slot(&executor, request).await?;
        assert!(
            matches!(read, read_stream_slot_response::Result::NotFound(_)),
            "{what}: {read:?}"
        );
    }
    let own = read_success(&executor, invocation_read(&agent, key, "json", "$result")).await?;
    assert_eq!(string_items(&own)?, json_items());
    Ok(())
}

#[test]
#[timeout("120s")]
async fn an_invocation_read_finds_the_stream_of_an_ok_result_and_none_for_an_err_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, component).await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "invocation-read-result"),
        )
        .await?;
    let streamed = run_in_invocation_session(
        &executor,
        &component,
        &agent,
        "guarded_json",
        data_value!(JSON_ITEMS, false),
    )
    .await?;
    let refused = run_in_invocation_session(
        &executor,
        &component,
        &agent,
        "guarded_json",
        data_value!(JSON_ITEMS, true),
    )
    .await?;

    let ok = read_success(
        &executor,
        invocation_read(&agent, streamed, "guarded_json", "$result"),
    )
    .await?;
    assert_eq!(
        string_items(&ok)?,
        json_items(),
        "the `$result` slot of an `ok` result is the stream in its `ok` case"
    );
    let err = read_slot(
        &executor,
        invocation_read(&agent, refused, "guarded_json", "$result"),
    )
    .await?;
    assert!(
        matches!(err, read_stream_slot_response::Result::NotFound(_)),
        "an `err` result has no stream, so its `$result` slot names nothing: {err:?}"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn a_public_session_read_finds_the_stream_of_an_ok_result_and_none_for_an_err_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, component).await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "public-read-result"),
        )
        .await?;

    let streamed = start_guarded_json_session(&executor, &component, &agent, false).await?;
    wait_invocation_finished(&executor, &agent, streamed.invocation()).await?;
    // The `ok` case returns the stream before it produces the items, so the stream closes
    // after the invocation finished. It is the only stream of the agent.
    executor
        .wait_for_oplog(
            &agent,
            SETTLE_TIMEOUT,
            "the stream of the `ok` result to close",
            |oplog| {
                oplog
                    .iter()
                    .any(|entry| matches!(entry.entry, PublicOplogEntry::StreamTerminal(_)))
            },
        )
        .await?;
    let refused = start_guarded_json_session(&executor, &component, &agent, true).await?;
    wait_invocation_finished(&executor, &agent, refused.invocation()).await?;

    let ok = read_success(&executor, streamed.result_read(&agent)).await?;
    assert_eq!(
        string_items(&ok)?,
        json_items(),
        "the `$result` slot of an `ok` result is the stream in its `ok` case"
    );
    assert!(ok.closed, "the stream of the `ok` result is closed");
    let err = read_slot(&executor, refused.result_read(&agent)).await?;
    assert!(
        matches!(err, read_stream_slot_response::Result::NotFound(_)),
        "an `err` result has no stream, so its `$result` slot names nothing: {err:?}"
    );
    Ok(())
}

/// A public session of `guarded_json` and its creation.
struct PublicSession {
    id: String,
    created: CreateStreamSessionSuccess,
}

impl PublicSession {
    fn invocation(&self) -> InvocationId {
        self.created
            .invocation_key
            .expect("a created session has an invocation")
            .into()
    }

    /// A read of the session's `$result` slot from the start, without waiting.
    fn result_read(&self, agent: &OwnedAgentId) -> ReadStreamSlotRequest {
        ReadStreamSlotRequest {
            route_scope: ROUTE_SCOPE.into(),
            agent_id: Some(agent.agent_id.into()),
            environment_id: Some(agent.environment_id.into()),
            auth_ctx: Some(AuthCtx::System.into()),
            session: self.id.clone(),
            slot: "$result".into(),
            expected_method: "guarded_json".into(),
            max_items: JSON_ITEMS + 1,
            max_bytes: MAX_READ_BYTES,
            admission: StreamSlotReadAdmission::TouchingOriginGet as i32,
            invocation_key: self.created.invocation_key,
            ..Default::default()
        }
    }
}

/// Creates a public session of `guarded_json` on `agent`, which streams `JSON_ITEMS` items in
/// its `ok` case, or refuses with its `err` case when `refuse` is set.
async fn start_guarded_json_session(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &OwnedAgentId,
    refuse: bool,
) -> anyhow::Result<PublicSession> {
    let id = Uuid::new_v4().to_string();
    let mut start = executor
        .invocation(component, "guarded_json")
        .on_agent(agent)
        .idempotency_key(&IdempotencyKey::new(id.clone()))
        .input(data_value!(JSON_ITEMS, refuse))?
        .build()?;
    start.auth_ctx = Some(AuthCtx::System.into());
    start.attempt_id = Some(Uuid::new_v4().into());
    let created = create_session(
        executor,
        CreateStreamSessionRequest {
            route_scope: ROUTE_SCOPE.into(),
            public_session_id: id.clone(),
            expiry_policy: Some(StreamSessionExpiryPolicy {
                kind: Some(ExpiryKind::TtlSeconds(LONG_TTL_SECONDS)),
            }),
            invocation: Some(start),
        },
    )
    .await?;
    Ok(PublicSession { id, created })
}

async fn wait_invocation_finished(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    key: InvocationId,
) -> anyhow::Result<()> {
    executor
        .wait_for_oplog(
            agent,
            SETTLE_TIMEOUT,
            "the invocation of the session to finish",
            |oplog| {
                oplog.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(params)
                        if params.invocation_id == key)
                })
            },
        )
        .await?;
    Ok(())
}

#[test]
#[timeout("120s")]
async fn an_invocation_read_admits_only_the_system(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, component).await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "invocation-read-system-only"),
        )
        .await?;
    let key = run_in_invocation_session(
        &executor,
        &component,
        &agent,
        "json",
        data_value!(JSON_ITEMS, 0u64),
    )
    .await?;

    let user_read = read_slot(
        &executor,
        ReadStreamSlotRequest {
            auth_ctx: Some(executor.auth_ctx().into()),
            ..invocation_read(&agent, key, "json", "$result")
        },
    )
    .await?;
    assert!(
        matches!(
            &user_read,
            read_stream_slot_response::Result::Failure(failure)
                if matches!(
                    &failure.error,
                    Some(golem_api_grpc::proto::golem::worker::v1::worker_execution_error::Error::InvalidRequest(error))
                        if error.details.contains("system-only action")
                )
        ),
        "a user read by invocation was not refused as system-only: {user_read:?}"
    );
    let system_read =
        read_success(&executor, invocation_read(&agent, key, "json", "$result")).await?;
    assert_eq!(string_items(&system_read)?, json_items());
    Ok(())
}
