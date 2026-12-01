// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use async_trait::async_trait;

use golem_api_grpc::proto::golem::worker::{
    DurableStreamMapping, InvocationAccepted, StreamInvocationIdentity, UpdateMode,
    invocation_request, invocation_response,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    CreateStreamSessionRequest, CreateWorkerRequest, ForkWorkerRequest, ResumeWorkerRequest,
    StreamSessionCreationIntent, create_worker_response, fork_worker_response,
    resume_worker_response, worker_executor_client::WorkerExecutorClient,
};
use golem_common::model::InterruptKind;
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentConfigEntryDto, ResolvedRevert, RevertWorkerTarget};
use golem_common::model::agent::{
    AgentInvocationMode, AgentOrigin, AgentTypeName, InvocationFreshnessDisposition,
};
use golem_common::model::caller::Caller;
use golem_common::model::card::{CardId, ScopeCard, StoredCard};
use golem_common::model::component::ComponentRevision;
use golem_common::model::durable_stream::{
    DurableStreamReadRequest, StreamAttachmentControlRequest, StreamSessionRecord,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_common::model::{
    AgentFingerprint, AgentId, AgentInvocationOutput, AgentStatus, IdempotencyKey,
    InvocationStatus, OwnedAgentId, PromiseId, Timestamp,
};
use golem_common::schema::{FromSchema, SchemaValue};
use golem_schema::proto::golem::schema::SchemaValue as ProtoSchemaValue;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor::services::rpc::{
    DurableRpcInvocationResult, DurableStreamRemoteError, RemoteInvocationRpc, Rpc, RpcDemand,
    RpcError,
};
use golem_worker_executor::services::shard::ShardService;
use golem_worker_executor::services::worker_proxy::{WorkerProxy, WorkerProxyError};
use golem_worker_executor::worker::target::ResolvedTarget;
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::{
    TestContext, TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies,
    start_with_overrides,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio_stream::StreamExt;
use tonic::transport::Channel;
use tonic_tracing_opentelemetry::middleware::client::OtelGrpcService;

type Client = WorkerExecutorClient<OtelGrpcService<Channel>>;

/// Routes fork activation back to the single test executor instead of requiring worker-service.
pub(crate) async fn start_with_local_resume(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    lose_resume_response: bool,
) -> anyhow::Result<TestWorkerExecutor> {
    start_with_resume_checkpoint(
        deps,
        context,
        lose_resume_response,
        None,
        TestExecutorOverrides::default(),
    )
    .await
}

/// Starts an executor with `overrides` whose fork activation stays local.
pub(crate) async fn start_with_local_resume_and(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<TestWorkerExecutor> {
    start_with_resume_checkpoint(deps, context, false, None, overrides).await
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
        TestExecutorOverrides {
            configure: Some(Arc::new(
                move |config: &mut golem_worker_executor::services::golem_config::GolemConfig| {
                    config.oplog.default_snapshotting = snapshot_policy.clone();
                },
            )),
            ..Default::default()
        },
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

#[derive(Default)]
pub(crate) struct RemoteRpcEvidence {
    pub(crate) sessions: std::sync::atomic::AtomicUsize,
    pub(crate) joined_observer_acceptances: std::sync::atomic::AtomicUsize,
    pub(crate) resume_attach_requests: std::sync::atomic::AtomicUsize,
}

/// Keeps fork activation local, but forces durable streaming RPC through the executor's tonic API.
pub(crate) async fn start_with_remote_streaming_rpc(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
) -> anyhow::Result<(TestWorkerExecutor, Arc<RemoteRpcEvidence>)> {
    let client = Arc::new(Mutex::new(None));
    let proxy = Arc::new(OnceLock::<Arc<dyn WorkerProxy>>::new());
    let shard = Arc::new(OnceLock::<Arc<dyn ShardService>>::new());
    let evidence = Arc::new(RemoteRpcEvidence::default());
    let account_id = context.account_id;
    let executor = start_with_overrides(
        deps,
        context,
        TestExecutorOverrides {
            wrap_shard_service: Some(Arc::new({
                let shard = shard.clone();
                move |inner| {
                    let _ = shard.set(inner.clone());
                    inner
                }
            })),
            wrap_worker_proxy: Some(Arc::new({
                let client = client.clone();
                let proxy = proxy.clone();
                let evidence = evidence.clone();
                move |inner| {
                    let wrapped: Arc<dyn WorkerProxy> = Arc::new(LocalResumeProxy {
                        inner,
                        client: client.clone(),
                        component_owner_account_id: Some(account_id),
                        fork_owner: None,
                        evidence: Some(evidence.clone()),
                        lose_response: Arc::new(AtomicBool::new(false)),
                        checkpoint: Arc::new(Mutex::new(None)),
                        prepare_on_executor: false,
                    });
                    let _ = proxy.set(wrapped.clone());
                    wrapped
                }
            })),
            wrap_rpc: Some(Arc::new(move |inner| {
                Arc::new(StreamingRemoteRpc {
                    inner,
                    remote: RemoteInvocationRpc::new(
                        proxy.get().expect("worker proxy initialized").clone(),
                        shard.get().expect("shard service initialized").clone(),
                    ),
                })
            })),
            ..Default::default()
        },
    )
    .await?;
    *client.lock().unwrap() = Some(executor.client.clone());
    Ok((executor, evidence))
}

async fn start_with_resume_checkpoint(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    lose_resume_response: bool,
    checkpoint: Option<Arc<tokio::sync::Notify>>,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<TestWorkerExecutor> {
    start_with_resume_checkpoint_and_fork_owner(
        deps,
        context,
        lose_resume_response,
        checkpoint,
        overrides,
        None,
    )
    .await
}

/// As `start_with_resume_checkpoint`; with a `fork_owner`, `fork-agent` reaches the test
/// executor's `fork_worker` the way worker-service forwards it.
async fn start_with_resume_checkpoint_and_fork_owner(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    lose_resume_response: bool,
    checkpoint: Option<Arc<tokio::sync::Notify>>,
    overrides: TestExecutorOverrides,
    fork_owner: Option<AccountId>,
) -> anyhow::Result<TestWorkerExecutor> {
    let client = Arc::new(Mutex::new(None));
    let target = client.clone();
    let lose_response = Arc::new(AtomicBool::new(lose_resume_response));
    let checkpoint = Arc::new(Mutex::new(checkpoint));
    let executor = start_with_overrides(
        deps,
        context,
        TestExecutorOverrides {
            wrap_worker_proxy: Some(Arc::new(move |inner| {
                Arc::new(LocalResumeProxy {
                    inner,
                    client: target.clone(),
                    component_owner_account_id: None,
                    fork_owner,
                    evidence: None,
                    lose_response: lose_response.clone(),
                    checkpoint: checkpoint.clone(),
                    prepare_on_executor: false,
                })
            })),
            ..overrides
        },
    )
    .await?;
    *client.lock().unwrap() = Some(executor.client.clone());
    Ok(executor)
}

struct StreamingRemoteRpc {
    inner: Arc<dyn Rpc>,
    remote: RemoteInvocationRpc,
}

#[async_trait]
impl Rpc for StreamingRemoteRpc {
    async fn invocation_handle(
        &self,
        invocation_id: &golem_common::model::OwnedInvocationId,
        caller: &golem_common::model::caller::Caller,
        operation: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation,
        auth: &AuthCtx,
    ) -> Result<
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess,
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        self.inner
            .invocation_handle(invocation_id, caller, operation, auth)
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
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, golem_service_base::error::worker_executor::WorkerExecutorError>
    {
        self.inner
            .create_and_initialize(
                target,
                exclusive,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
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
        config: Vec<AgentConfigEntryDto>,
        auth: &AuthCtx,
        card: Option<ScopeCard>,
    ) -> Result<SchemaValue, RpcError> {
        self.inner
            .invoke_and_await(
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
                config,
                auth,
                card,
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
        config: Vec<AgentConfigEntryDto>,
        auth: &AuthCtx,
        card: Option<ScopeCard>,
    ) -> Result<DurableRpcInvocationResult, RpcError> {
        self.remote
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
                config,
                auth,
                card,
            )
            .await
    }

    async fn control_durable_stream_attachment(
        &self,
        request: StreamAttachmentControlRequest,
        auth: &AuthCtx,
    ) -> Result<bool, DurableStreamRemoteError<RpcError>> {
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
                config,
                auth,
            )
            .await
    }
}

struct LocalResumeProxy {
    inner: Arc<dyn WorkerProxy>,
    client: Arc<Mutex<Option<Client>>>,
    component_owner_account_id: Option<AccountId>,
    /// The account that owns the components whose agents are forked on the test executor.
    fork_owner: Option<AccountId>,
    evidence: Option<Arc<RemoteRpcEvidence>>,
    lose_response: Arc<AtomicBool>,
    checkpoint: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,
    /// Sends preparations to the test executor the way worker-service forwards them.
    prepare_on_executor: bool,
}

/// Remote RPC whose target preparation reaches the test executor's `prepare_worker`, as it does
/// through worker-service when the target lives on another executor.
pub(crate) fn remote_rpc_preparing_on(
    executor: &TestWorkerExecutor,
    component_owner_account_id: AccountId,
    inner: Arc<dyn WorkerProxy>,
    shard_service: Arc<dyn ShardService>,
) -> RemoteInvocationRpc {
    RemoteInvocationRpc::new(
        Arc::new(LocalResumeProxy {
            inner,
            client: Arc::new(Mutex::new(Some(executor.client.clone()))),
            component_owner_account_id: Some(component_owner_account_id),
            fork_owner: None,
            evidence: None,
            lose_response: Arc::new(AtomicBool::new(false)),
            checkpoint: Arc::new(Mutex::new(None)),
            prepare_on_executor: true,
        }),
        shard_service,
    )
}

#[async_trait]
impl WorkerProxy for LocalResumeProxy {
    async fn invocation_handle(
        &self,
        request: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess,
        WorkerProxyError,
    > {
        self.inner.invocation_handle(request).await
    }

    async fn prepare(
        &self,
        agent: &ResolvedTarget,
        method: &str,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
        caller: &AgentId,
        env: HashMap<String, String>,
        stack: InvocationContextStack,
        config: Vec<AgentConfigEntryDto>,
        request_caller: golem_common::model::caller::Caller,
        auth: &AuthCtx,
        key: Option<IdempotencyKey>,
        freshness: InvocationFreshnessDisposition,
    ) -> Result<AgentFingerprint, WorkerProxyError> {
        if self.prepare_on_executor {
            let mut client = self
                .client
                .lock()
                .unwrap()
                .clone()
                .expect("test executor connected");
            let target = agent.to_proto().map_err(WorkerProxyError::InternalError)?;
            let (constructor, unkeyed_id) = match (target.target.target, target.constructor) {
                (Some(golem_api_grpc::proto::golem::worker::agent_target::Target::Key(key)), _) => {
                    (Some(key), None)
                }
                (
                    Some(golem_api_grpc::proto::golem::worker::agent_target::Target::Id(id)),
                    constructor,
                ) => (constructor, Some(id)),
                (None, constructor) => (constructor, None),
            };
            let response = client
                .prepare_worker(CreateWorkerRequest {
                    constructor,
                    unkeyed_id,
                    invocation,
                    component_id: target.component_id,
                    env,
                    config: config.into_iter().map(Into::into).collect(),
                    component_owner_account_id: self.component_owner_account_id.map(Into::into),
                    environment_id: Some(agent.owned_agent_id.environment_id.into()),
                    ignore_already_existing: true,
                    auth_ctx: Some(auth.clone().into()),
                    caller: Some(request_caller.into()),
                    invocation_context: Some(
                        golem_api_grpc::proto::golem::worker::InvocationContext {
                            parent: Some((*caller).into()),
                            env: HashMap::new(),
                            tracing: Some(stack.into()),
                        },
                    ),
                    idempotency_key: key.map(Into::into),
                    freshness_disposition: match freshness {
                        InvocationFreshnessDisposition::KnownFresh => golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::KnownFresh as i32,
                        InvocationFreshnessDisposition::MayExist => golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist as i32,
                    },
                })
                .await
                .map_err(|status| {
                    WorkerProxyError::InternalError(WorkerExecutorError::unknown(
                        status.to_string(),
                    ))
                })?
                .into_inner();
            return match response.result {
                Some(create_worker_response::Result::Success(success)) => Ok(AgentFingerprint(
                    success
                        .instance_id
                        .ok_or_else(|| {
                            WorkerProxyError::InternalError(WorkerExecutorError::unknown(
                                "prepare_worker returned no fingerprint",
                            ))
                        })?
                        .into(),
                )),
                Some(create_worker_response::Result::Failure(error)) => {
                    Err(WorkerProxyError::InternalError(
                        WorkerExecutorError::unknown(format!("{error:?}")),
                    ))
                }
                None => Err(WorkerProxyError::InternalError(
                    WorkerExecutorError::unknown("prepare_worker returned no result"),
                )),
            };
        }
        self.inner
            .prepare(
                agent,
                method,
                invocation,
                caller,
                env,
                stack,
                config,
                request_caller,
                auth,
                key,
                freshness,
            )
            .await
    }

    async fn resume(
        &self,
        owned_agent_id: &OwnedAgentId,
        force: bool,
        auth_ctx: &AuthCtx,
    ) -> Result<(), WorkerProxyError> {
        let mut client = self
            .client
            .lock()
            .unwrap()
            .clone()
            .expect("test executor connected");
        let response = client
            .resume_worker(ResumeWorkerRequest {
                agent_id: Some(owned_agent_id.agent_id.into()),
                environment_id: Some(owned_agent_id.environment_id.into()),
                force: Some(force),
                auth_ctx: Some(auth_ctx.clone().into()),
                caller: Some(callers::anonymous().into()),
                expected_fingerprint: None,
            })
            .await?
            .into_inner();
        match response.result {
            Some(resume_worker_response::Result::Success(_)) => {
                let checkpoint = self.checkpoint.lock().unwrap().take();
                if let Some(checkpoint) = checkpoint {
                    checkpoint.notify_one();
                    std::future::pending::<()>().await;
                }
                if self.lose_response.swap(false, Ordering::SeqCst) {
                    Err(WorkerProxyError::InternalError(
                        WorkerExecutorError::runtime("lost fork resume response"),
                    ))
                } else {
                    Ok(())
                }
            }
            Some(resume_worker_response::Result::Failure(error)) => Err(
                WorkerProxyError::InternalError(WorkerExecutorError::try_from(error).map_err(
                    |error| WorkerProxyError::InternalError(WorkerExecutorError::runtime(error)),
                )?),
            ),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::runtime("missing resume result"),
            )),
        }
    }

    async fn create(
        &self,
        agent: &ResolvedTarget,
        exclusive: bool,
        caller: &AgentId,
        env: HashMap<String, String>,
        stack: InvocationContextStack,
        config: Vec<AgentConfigEntryDto>,
        request_caller: golem_common::model::caller::Caller,
        auth: &AuthCtx,
        idempotency_key: Option<IdempotencyKey>,
    ) -> Result<AgentFingerprint, WorkerProxyError> {
        self.inner
            .create(
                agent,
                exclusive,
                caller,
                env,
                stack,
                config,
                request_caller,
                auth,
                idempotency_key,
            )
            .await
    }

    async fn invoke_agent(
        &self,
        agent: &ResolvedTarget,
        method: String,
        input: SchemaValue,
        mode: AgentInvocationMode,
        schedule_at: Option<jiff::Timestamp>,
        key: Option<IdempotencyKey>,
        freshness: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        caller: AgentId,
        env: HashMap<String, String>,
        stack: InvocationContextStack,
        config: Vec<AgentConfigEntryDto>,
        request_caller: golem_common::model::caller::Caller,
        environment: EnvironmentId,
        auth: &AuthCtx,
        card: Option<ScopeCard>,
        requires_own_record: bool,
    ) -> Result<AgentInvocationOutput, WorkerProxyError> {
        self.inner
            .invoke_agent(
                agent,
                method,
                input,
                mode,
                schedule_at,
                key,
                freshness,
                expected_callee_fingerprint,
                caller,
                env,
                stack,
                config,
                request_caller,
                environment,
                auth,
                card,
                requires_own_record,
            )
            .await
    }

    async fn invoke_agent_session(
        &self,
        request: golem_worker_executor::services::worker_proxy::InvocationRequestStream,
    ) -> Result<
        golem_worker_executor::services::worker_proxy::InvocationResponseStream,
        WorkerProxyError,
    > {
        let evidence = self.evidence.clone();
        let account_id = self.component_owner_account_id;
        let (requests, receiver) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            let mut request = request;
            while let Some(mut request) = request.next().await {
                if let Some(evidence) = &evidence {
                    evidence.sessions.fetch_add(1, Ordering::SeqCst);
                    match &mut request.request {
                        Some(invocation_request::Request::Start(start)) => {
                            start.component_owner_account_id = account_id.map(Into::into);
                        }
                        Some(invocation_request::Request::ResumeAttach(_)) => {
                            evidence
                                .resume_attach_requests
                                .fetch_add(1, Ordering::SeqCst);
                        }
                        _ => {}
                    }
                }
                if requests.send(request).await.is_err() {
                    break;
                }
            }
        });
        let mut client = self
            .client
            .lock()
            .unwrap()
            .clone()
            .expect("test executor connected");
        let mut responses = client
            .invoke_agent_session(tokio_stream::wrappers::ReceiverStream::new(receiver))
            .await?
            .into_inner();
        let evidence = self.evidence.clone();
        let (outbound, inbound) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            loop {
                let response = responses.message().await;
                if let Ok(Some(response)) = &response
                    && let Some(invocation_response::Response::Accepted(accepted)) =
                        &response.response
                    && accepted.joined_origin_observer
                    && let Some(evidence) = &evidence
                {
                    evidence
                        .joined_observer_acceptances
                        .fetch_add(1, Ordering::SeqCst);
                }
                let response = match response {
                    Ok(Some(response)) => Ok(response),
                    Ok(None) => break,
                    Err(error) => Err(error),
                };
                if outbound.send(response).await.is_err() {
                    break;
                }
            }
        });
        Ok(Box::pin(tokio_stream::wrappers::ReceiverStream::new(
            inbound,
        )))
    }

    async fn control_durable_stream_attachment(
        &self,
        request: golem_common::model::durable_stream::StreamAttachmentControlRequest,
        auth: &AuthCtx,
    ) -> Result<bool, DurableStreamRemoteError<WorkerProxyError>> {
        self.inner
            .control_durable_stream_attachment(request, auth)
            .await
    }

    async fn read_durable_stream_segment(
        &self,
        request: golem_common::model::durable_stream::DurableStreamReadRequest,
        auth: &AuthCtx,
    ) -> Result<
        Vec<u8>,
        golem_worker_executor::services::rpc::DurableStreamRemoteError<WorkerProxyError>,
    > {
        self.inner.read_durable_stream_segment(request, auth).await
    }

    async fn deliver_card_transfer(
        &self,
        agent: &AgentId,
        environment: EnvironmentId,
        transfer: uuid::Uuid,
        source_card: CardId,
        card: &StoredCard,
    ) -> Result<(), WorkerProxyError> {
        self.inner
            .deliver_card_transfer(agent, environment, transfer, source_card, card)
            .await
    }

    async fn update(
        &self,
        agent: &OwnedAgentId,
        revision: ComponentRevision,
        mode: UpdateMode,
        disable_wakeup: bool,
        requester: golem_common::model::caller::Caller,
        auth: &AuthCtx,
    ) -> Result<(), WorkerProxyError> {
        self.inner
            .update(agent, revision, mode, disable_wakeup, requester, auth)
            .await
    }

    async fn fork_worker(
        &self,
        source: &OwnedAgentId,
        target: &AgentId,
        cut: &OplogIndex,
        caller: golem_common::model::caller::Caller,
        auth: &AuthCtx,
    ) -> Result<(), WorkerProxyError> {
        let Some(owner) = self.fork_owner else {
            return self
                .inner
                .fork_worker(source, target, cut, caller, auth)
                .await;
        };
        let mut client = self
            .client
            .lock()
            .unwrap()
            .clone()
            .expect("test executor connected");
        let response = client
            .fork_worker(ForkWorkerRequest {
                component_owner_account_id: Some(owner.into()),
                source_agent_id: Some(source.agent_id.into()),
                target_agent_id: Some((*target).into()),
                oplog_index_cutoff: (*cut).into(),
                environment_id: Some(source.environment_id.into()),
                auth_ctx: Some(auth.clone().into()),
                caller: Some(caller.into()),
                component_owner_account_email: String::new(),
                expected_fingerprint: None,
            })
            .await?
            .into_inner();
        match response.result {
            Some(fork_worker_response::Result::Success(_)) => Ok(()),
            Some(fork_worker_response::Result::Failure(error)) => Err(
                WorkerProxyError::InternalError(WorkerExecutorError::try_from(error).map_err(
                    |error| WorkerProxyError::InternalError(WorkerExecutorError::runtime(error)),
                )?),
            ),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::runtime("missing fork result"),
            )),
        }
    }

    async fn revert(
        &self,
        agent: &OwnedAgentId,
        target: RevertWorkerTarget,
        resolved: Option<ResolvedRevert>,
        auth: &AuthCtx,
    ) -> Result<(), WorkerProxyError> {
        self.inner.revert(agent, target, resolved, auth).await
    }

    async fn complete_promise(
        &self,
        environment_id: EnvironmentId,
        id: PromiseId,
        data: Vec<u8>,
        auth: &AuthCtx,
    ) -> Result<bool, WorkerProxyError> {
        self.inner
            .complete_promise(environment_id, id, data, auth)
            .await
    }

    async fn cancel_invocation(
        &self,
        agent: &OwnedAgentId,
        key: golem_common::model::InvocationId,
        auth: &AuthCtx,
    ) -> Result<bool, WorkerProxyError> {
        self.inner.cancel_invocation(agent, key, auth).await
    }

    async fn lookup_invocation_status(
        &self,
        agent: &AgentId,
        key: golem_common::model::InvocationId,
        env: Option<EnvironmentId>,
        auth: &AuthCtx,
    ) -> Result<InvocationStatus, WorkerProxyError> {
        self.inner
            .lookup_invocation_status(agent, key, env, auth)
            .await
    }

    async fn process_oplog_entries(
        &self,
        agent: &AgentId,
        env: EnvironmentId,
        component: golem_common::model::component::ComponentId,
        revision: ComponentRevision,
        key: golem_common::model::InvocationId,
        account: AccountId,
        config: Vec<(String, String)>,
        metadata: golem_api_grpc::proto::golem::worker::AgentMetadata,
        first: OplogIndex,
        entries: Vec<golem_api_grpc::proto::golem::worker::RawOplogEntry>,
        auth: &AuthCtx,
        caller: &golem_common::model::caller::Caller,
    ) -> Result<(), WorkerProxyError> {
        self.inner
            .process_oplog_entries(
                agent, env, component, revision, key, account, config, metadata, first, entries,
                auth, caller,
            )
            .await
    }
}

use crate::Tracing;
use golem_common::model::ScanCursor;
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{LastUniqueId, PrecompiledComponent};
use test_r::{inherit_test_dep, test, timeout};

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

#[test]
#[timeout("120s")]
async fn cancelling_fork_during_source_copy_preserves_source_and_leaves_target_absent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::AgentStatus;
    use golem_common::model::agent::AgentMode;
    use golem_common::model::oplog::{CreateRequest, CreateRequestKind};
    use golem_worker_executor::derive_disjoint_sqlite_config;
    use golem_worker_executor::services::{HasOplogService, HasWorkerForkService};
    use golem_worker_executor::storage::indexed::IndexedStorage;
    use golem_worker_executor::storage::indexed::sqlite::SqliteIndexedStorage;
    use golem_worker_executor_test_utils::sqlite_storage_config;
    use std::time::Duration;

    let context = TestContext::new(last_unique_id);
    let executor = start_with_local_resume(deps, &context, false).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let source_name = agent_key!("Counter", "cancel-fork-source-copy");
    let source = executor
        .start_agent(&component.id, source_name.clone())
        .await?;
    for expected in [1, 2] {
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &source_name, "increment", data_value!())
                .await?
                .into_typed::<u32>()?,
            expected
        );
    }
    executor
        .wait_for_status(&source, AgentStatus::Idle, Duration::from_secs(10))
        .await?;
    executor.commit_oplog(&source.agent_id).await?;
    let before = executor.stored_oplog(&source.agent_id).await;
    let cut = OplogIndex::from_u64(before.len() as u64);
    let target = fresh_fork_target(&source);
    let worker = executor.active_agent(&source).await.unwrap().primary();
    let oplog_service = worker.oplog_service();
    // Read the same database as start_with_local_resume, without going through oplog caches.
    let indexed = SqliteIndexedStorage::configured(
        &derive_disjoint_sqlite_config(&sqlite_storage_config(deps, &context), "indexed"),
        2,
        1,
    )
    .await?;
    let (copy_entered, release_copy) =
        executor.gate_next_oplog_read(&source.agent_id, OplogIndex::INITIAL);
    let fork = tokio::spawn({
        let service = worker.worker_fork_service();
        let source = source.clone();
        let target = target.clone();
        let auth_ctx = executor.auth_ctx();
        let account_id = context.account_id;
        async move {
            service
                .fork(
                    account_id,
                    &source,
                    &target.agent_id,
                    cut,
                    &auth_ctx,
                    CreateRequest::new(
                        CreateRequestKind::Fork,
                        None,
                        callers::anonymous(),
                        &InvocationContextStack::fresh(),
                    ),
                    None,
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), copy_entered).await??;
    // Abort the service future itself, not a client request whose server task could continue.
    fork.abort();
    assert!(matches!(fork.await, Err(error) if error.is_cancelled()));
    assert!(
        release_copy.is_closed(),
        "the cancelled copy must drop its read gate"
    );
    drop(release_copy);
    assert!(!oplog_service.exists(&target, AgentMode::Durable).await?);
    assert!(
        !indexed
            .observe_agent("test", "cancelled_fork_target", &target)
            .await?
            .has_data,
        "a cancelled stage must not count as target presence"
    );
    assert_eq!(executor.stored_oplog(&source.agent_id).await, before);
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &source_name, "increment", data_value!())
            .await?
            .into_typed::<u32>()?,
        3,
        "cancelling the copy must release the source lifecycle guard"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn cancelling_fork_waiting_for_target_guard_leaves_retry_unblocked(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::AgentStatus;
    use golem_common::model::agent::AgentMode;
    use golem_common::model::oplog::{CreateRequest, CreateRequestKind};
    use golem_service_base::db::PoolApi;
    use golem_service_base::db::sqlite::SqlitePool;
    use golem_worker_executor::derive_disjoint_sqlite_config;
    use golem_worker_executor::services::{HasOplogService, HasWorkerForkService};
    use golem_worker_executor::storage::indexed::IndexedStorage;
    use golem_worker_executor::storage::indexed::sqlite::SqliteIndexedStorage;
    use golem_worker_executor_test_utils::sqlite_storage_config;
    use std::time::Duration;

    let context = TestContext::new(last_unique_id);
    let executor = start_with_local_resume(deps, &context, false).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let source_name = agent_key!("Counter", "cancel-fork-target-guard");
    let source = executor
        .start_agent(&component.id, source_name.clone())
        .await?;
    for expected in [1, 2] {
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &source_name, "increment", data_value!())
                .await?
                .into_typed::<u32>()?,
            expected
        );
    }
    executor
        .wait_for_status(&source, AgentStatus::Idle, Duration::from_secs(10))
        .await?;
    executor.commit_oplog(&source.agent_id).await?;
    let before = executor.stored_oplog(&source.agent_id).await;
    let cut = OplogIndex::from_u64(before.len() as u64);
    let target = fresh_fork_target(&source);
    let worker = executor.active_agent(&source).await.unwrap().primary();
    let oplog_service = worker.oplog_service();
    let sqlite_config =
        derive_disjoint_sqlite_config(&sqlite_storage_config(deps, &context), "indexed");
    let indexed = SqliteIndexedStorage::configured(&sqlite_config, 2, 1).await?;
    let pool = SqlitePool::configured(&sqlite_config).await?;
    let stage_rows = || async {
        pool.with_ro("test", "fork_stage_rows")
            .fetch_one_as(sqlx::query_as::<_, (i64,)>(
                "SELECT COUNT(*) FROM index_storage WHERE namespace = 'durable-worker-staged-oplog'",
            ))
            .await
    };

    // Acquire the real guard before arming the wrapper, so only the fork can enter the gate.
    let target_guard = oplog_service.lock_lifecycle(&target.agent_id).await;
    let (publication_entered, release_publication) =
        executor.gate_next_oplog_lifecycle(&target.agent_id);
    let fork_service = worker.worker_fork_service();
    let auth_ctx = executor.auth_ctx();
    let mut fork = Box::pin(fork_service.fork(
        context.account_id,
        &source,
        &target.agent_id,
        cut,
        &auth_ctx,
        CreateRequest::new(
            CreateRequestKind::Fork,
            None,
            callers::anonymous(),
            &InvocationContextStack::fresh(),
        ),
        None,
    ));
    tokio::select! {
        result = &mut fork => panic!("fork completed before target lifecycle acquisition: {result:?}"),
        entered = tokio::time::timeout(Duration::from_secs(10), publication_entered) => entered??,
    }
    release_publication.send(()).unwrap();
    assert!(
        futures::poll!(fork.as_mut()).is_pending(),
        "the actual fork must wait for the held target guard after the wrapper resumes"
    );
    let (staged_before,) = stage_rows().await?;
    assert!(
        staged_before > 0,
        "the hidden copy must already be committed"
    );
    assert!(!oplog_service.exists(&target, AgentMode::Durable).await?);

    // Drop the actual service future while it awaits publication's target guard.
    drop(fork);
    assert!(
        !indexed
            .observe_agent("test", "cancelled_target_guard", &target)
            .await?
            .has_data
    );
    assert!(!oplog_service.exists(&target, AgentMode::Durable).await?);
    assert_eq!(executor.stored_oplog(&source.agent_id).await, before);
    drop(target_guard);
    fork_service
        .fork(
            context.account_id,
            &source,
            &target.agent_id,
            cut,
            &auth_ctx,
            CreateRequest::new(
                CreateRequestKind::Fork,
                None,
                callers::anonymous(),
                &InvocationContextStack::fresh(),
            ),
            None,
        )
        .await?;
    assert!(oplog_service.exists(&target, AgentMode::Durable).await?);
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &source_name, "increment", data_value!())
            .await?
            .into_typed::<u32>()?,
        3
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn exported_fork_initial_content_and_receipt_survive_lost_resume_response(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::InvocationStart;
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        AppendToStreamSlotRequest, ExternalStreamProducer, ForkStreamSlotRequest,
        ReadStreamSlotRequest, StreamSessionExpiryPolicy, StreamSlotReadAdmission,
        TypedStreamSlotItems, append_to_stream_slot_request, append_to_stream_slot_response,
        create_stream_session_response, fork_stream_slot_rejection::Reason,
        fork_stream_slot_response, read_stream_slot_response, stream_session_expiry_policy,
        stream_slot_item,
    };
    use golem_common::schema::{schema_value_to_proto_with_streams, stream::SchemaValueStream};
    use prost::Message;
    use uuid::Uuid;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_local_resume(deps, &context, true).await?;
    let component = executor
        .component_dep(&context.default_environment_id, component)
        .store()
        .await?;
    let source = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "export-fork-retry"),
        )
        .await?;
    let target = fresh_fork_target(&source).agent_id;
    let session = Uuid::new_v4().to_string();
    let input = schema_value_to_proto_with_streams(
        SchemaValue::Record {
            fields: vec![SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
                0u64,
            ))],
        },
        |stream| stream.take_host_endpoint::<u64>(),
    )
    .map_err(anyhow::Error::msg)?;
    let create_request = CreateStreamSessionRequest {
        route_scope: "[\"environment\",\"1\",\"route\"]".into(),
        public_session_id: session.clone(),
        expiry_policy: Some(StreamSessionExpiryPolicy {
            kind: Some(stream_session_expiry_policy::Kind::TtlSeconds(3_600)),
        }),
        creation_intent: StreamSessionCreationIntent::ExplicitPut as i32,
        invocation: Some(InvocationStart {
            target: Some(crate::agent::id_target(&source)),
            constructor: None,
            component_id: None,
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(AuthCtx::System.into()),
            component_owner_account_id: Some(component.account_id.into()),
            idempotency_key: Some(IdempotencyKey::new(session.clone()).into()),
            method_name: Some("echo".into()),
            input: Some(input),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        }),
    };
    let created = executor
        .client
        .clone()
        .create_stream_session(create_request.clone())
        .await?
        .into_inner();
    let result = created.result;
    let Some(create_stream_session_response::Result::Success(created)) = result else {
        panic!("{result:?}");
    };
    assert_eq!(created.session, session);
    assert_ne!(
        golem_common::model::InvocationId::from(
            created
                .invocation_key
                .expect("creation returns the internal invocation key")
        )
        .to_string(),
        session,
        "durable public session IDs must not become invocation idempotency keys"
    );
    let replayed = executor
        .client
        .clone()
        .create_stream_session(create_request)
        .await?
        .into_inner();
    let result = replayed.result;
    let Some(create_stream_session_response::Result::Success(replayed)) = result else {
        panic!("{result:?}");
    };
    assert!(replayed.replayed);
    assert_eq!(replayed.invocation_key, created.invocation_key);
    assert_eq!(
        replayed.expiry_deadline_millis,
        created.expiry_deadline_millis
    );
    let initial_deadline = created
        .expiry_deadline_millis
        .expect("sliding session has a deadline");
    let read_metadata = |admission, invocation_key| ReadStreamSlotRequest {
        route_scope: "[\"environment\",\"1\",\"route\"]".into(),
        agent_id: Some(source.agent_id.into()),
        environment_id: Some(component.environment_id.into()),
        auth_ctx: Some(AuthCtx::System.into()),
        session: session.clone(),
        slot: "input".into(),
        expected_method: "echo".into(),
        max_items: 0,
        max_bytes: 1_000_000,
        admission,
        invocation_key,
        ..Default::default()
    };
    let head = executor
        .client
        .clone()
        .read_stream_slot(read_metadata(StreamSlotReadAdmission::Head as i32, None))
        .await?
        .into_inner()
        .message()
        .await?
        .unwrap();
    let Some(read_stream_slot_response::Result::Success(head)) = head.result else {
        anyhow::bail!("{head:?}");
    };
    assert_eq!(head.expiry_deadline_millis, Some(initial_deadline));
    for (admission, invocation_key) in [
        (StreamSlotReadAdmission::Head, None),
        (
            StreamSlotReadAdmission::Continuation,
            created.invocation_key,
        ),
    ] {
        let mut other_route = read_metadata(admission as i32, invocation_key);
        other_route.route_scope = "[\"environment\",\"1\",\"other-route\"]".into();
        let read = executor
            .client
            .clone()
            .read_stream_slot(other_route)
            .await?
            .into_inner()
            .message()
            .await?
            .unwrap();
        assert!(matches!(
            read.result,
            Some(read_stream_slot_response::Result::NotFound(_))
        ));
    }
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let touched = executor
        .client
        .clone()
        .read_stream_slot(read_metadata(
            StreamSlotReadAdmission::TouchingOriginGet as i32,
            None,
        ))
        .await?
        .into_inner()
        .message()
        .await?
        .unwrap();
    let Some(read_stream_slot_response::Result::Success(touched)) = touched.result else {
        anyhow::bail!("{touched:?}");
    };
    let touched_deadline = touched.expiry_deadline_millis.unwrap();
    assert_eq!(touched_deadline, initial_deadline);
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let continuation = executor
        .client
        .clone()
        .read_stream_slot(read_metadata(
            StreamSlotReadAdmission::Continuation as i32,
            touched.invocation_key,
        ))
        .await?
        .into_inner()
        .message()
        .await?
        .unwrap();
    let Some(read_stream_slot_response::Result::Success(continuation)) = continuation.result else {
        anyhow::bail!("{continuation:?}");
    };
    assert_eq!(continuation.expiry_deadline_millis, Some(touched_deadline));
    let append = |agent: &AgentId, value: &str| AppendToStreamSlotRequest {
        route_scope: "[\"environment\",\"1\",\"route\"]".into(),
        agent_id: Some((*agent).into()),
        environment_id: Some(component.environment_id.into()),
        auth_ctx: Some(AuthCtx::System.into()),
        session: session.clone(),
        slot: "input".into(),
        expected_method: "echo".into(),
        payload: Some(append_to_stream_slot_request::Payload::Values(
            TypedStreamSlotItems {
                values: vec![
                    golem_schema::proto::golem::schema::SchemaValue::try_from(SchemaValue::String(
                        value.into(),
                    ))
                    .unwrap()
                    .encode_to_vec(),
                ],
            },
        )),
        close: false,
        producer: Some(ExternalStreamProducer {
            id: "writer".into(),
            epoch: 0,
            sequence: 0,
        }),
    };
    let initial_append = append(&source.agent_id, "shared");
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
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
    assert_eq!(append_deadline, touched_deadline);
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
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
    let mut gap = append(&source.agent_id, "gap");
    gap.producer.as_mut().unwrap().sequence = 3;
    let gap = executor
        .client
        .clone()
        .append_to_stream_slot(gap)
        .await?
        .into_inner();
    assert!(matches!(
        gap.result,
        Some(append_to_stream_slot_response::Result::SequenceGap(_))
    ));
    assert_eq!(gap.expiry_deadline_millis, Some(duplicate_deadline));
    let request = ForkStreamSlotRequest {
        route_scope: "[\"environment\",\"1\",\"route\"]".into(),
        source_agent_id: Some(source.agent_id.into()),
        target_agent_id: Some(target.into()),
        environment_id: Some(component.environment_id.into()),
        auth_ctx: Some(AuthCtx::System.into()),
        session: session.clone(),
        slot: "input".into(),
        expected_method: "echo".into(),
        source_path: "/source/input".into(),
        initial_content: br#"["fork-initial", "fork-second"]"#.to_vec(),
        max_forks_per_session: 1,
        max_forks_per_second: 100,
        max_copied_bytes: 64 * 1024 * 1024,
        caller: Some(callers::anonymous().into()),
        ..Default::default()
    };
    let mut too_large = request.clone();
    too_large.max_copied_bytes = 0;
    let rejected = executor
        .client
        .clone()
        .fork_stream_slot(too_large)
        .await?
        .into_inner();
    assert!(
        matches!(rejected.result, Some(fork_stream_slot_response::Result::Rejected(ref rejection)) if rejection.reason == Reason::TooLarge as i32),
        "{rejected:?}"
    );
    // Keep the session writable, but unload its guest so no guest commit can consume the
    // hook or flush the injected entry before the fork commits its captured horizon.
    let suspend_timeout = Duration::from_secs(30);
    executor
        .interrupt_loaded_worker(
            &source.agent_id,
            InterruptKind::Suspend(Timestamp::now_utc()),
        )
        .await?;
    executor
        .wait_for_status(&source, AgentStatus::Suspended, suspend_timeout)
        .await?;
    tokio::time::timeout(suspend_timeout, async {
        while executor.worker_is_loaded(&source).await {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    executor.append_after_next_oplog_commit(&source.agent_id);
    let lost = executor
        .client
        .clone()
        .fork_stream_slot(request.clone())
        .await?
        .into_inner();
    assert!(
        matches!(
            lost.result,
            Some(fork_stream_slot_response::Result::Failure(_))
        ),
        "{lost:?}"
    );
    assert!(
        format!("{lost:?}").contains("lost fork resume response"),
        "fork snapshot must be committed before staging: {lost:?}"
    );
    let fork_append = executor
        .client
        .clone()
        .append_to_stream_slot(append(&target, "fork-writer"))
        .await?
        .into_inner();
    assert!(
        matches!(
            fork_append.result,
            Some(append_to_stream_slot_response::Result::Accepted(_))
        ),
        "fork must not inherit writer state: {fork_append:?}"
    );
    let mut source_append = append(&source.agent_id, "source-only");
    source_append.producer.as_mut().unwrap().sequence = 1;
    let accepted = executor
        .client
        .clone()
        .append_to_stream_slot(source_append)
        .await?
        .into_inner();
    assert!(
        matches!(
            accepted.result,
            Some(append_to_stream_slot_response::Result::Accepted(_))
        ),
        "source must remain writable after the fork: {accepted:?}"
    );
    // Live admission must be folded before any status-cache eviction or full oplog refold.
    let live_admissions = executor.export_fork_admissions(&source.agent_id).await?;
    assert_eq!(live_admissions.reservations.len(), 1);
    assert!(live_admissions.reservations.contains_key(&target));
    assert_eq!(live_admissions.session_counts.get(&session), Some(&1));
    executor.shutdown_and_wait_for_invocation_loops().await?;
    let admitted_before_restart = executor
        .export_fork_admission_records(&source.agent_id)
        .await?;
    assert_eq!(admitted_before_restart.len(), 1);
    executor.remove_cached_status(&source.agent_id).await?;
    drop(executor);
    let executor = start_with_local_resume(deps, &context, false).await?;
    let mut retry = request.clone();
    retry.max_forks_per_session = 0;
    retry.max_forks_per_second = 0;
    retry.max_copied_bytes = 0;
    let retried = executor
        .client
        .clone()
        .fork_stream_slot(retry)
        .await?
        .into_inner();
    let Some(fork_stream_slot_response::Result::Success(receipt)) = retried.result else {
        anyhow::bail!("{retried:?}");
    };
    assert!(receipt.replayed);
    assert_ne!(receipt.invocation_key, created.invocation_key);
    assert_eq!(
        receipt.fork_offset, prefix.offset,
        "default tail must retain the first cut"
    );
    let admitted_after_restart = executor
        .export_fork_admission_records(&source.agent_id)
        .await?;
    assert_eq!(admitted_after_restart, admitted_before_restart);
    let reconstructed = executor.export_fork_admissions(&source.agent_id).await?;
    assert_eq!(reconstructed.reservations.len(), 1);
    assert_eq!(
        reconstructed.reservations[&target].request_hash,
        admitted_before_restart[0].request_hash
    );
    assert_eq!(reconstructed.session_counts.get(&session), Some(&1));
    assert_eq!(
        reconstructed.updated_millis,
        admitted_before_restart[0].updated_millis
    );
    assert_eq!(
        reconstructed.credit_millis,
        Some(admitted_before_restart[0].credit_millis)
    );
    for (agent, expected) in [
        (&source.agent_id, vec!["shared", "source-only"]),
        (
            &target,
            vec!["shared", "fork-initial", "fork-second", "fork-writer"],
        ),
    ] {
        let read = executor
            .client
            .clone()
            .read_stream_slot(ReadStreamSlotRequest {
                route_scope: "[\"environment\",\"1\",\"route\"]".into(),
                agent_id: Some((*agent).into()),
                environment_id: Some(component.environment_id.into()),
                auth_ctx: Some(AuthCtx::System.into()),
                session: session.clone(),
                slot: "input".into(),
                expected_method: "echo".into(),
                max_items: 100,
                max_bytes: 1_000_000,
                admission: StreamSlotReadAdmission::Head as i32,
                ..Default::default()
            })
            .await?
            .into_inner()
            .message()
            .await?
            .unwrap();
        let Some(read_stream_slot_response::Result::Success(read)) = read.result else {
            anyhow::bail!("{read:?}");
        };
        let actual = read
            .items
            .iter()
            .map(|item| {
                let Some(stream_slot_item::Content::Value(bytes)) = &item.content else {
                    panic!("expected typed item")
                };
                SchemaValue::try_from(
                    golem_schema::proto::golem::schema::SchemaValue::decode(bytes.as_slice())
                        .unwrap(),
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            expected
                .into_iter()
                .map(|value| SchemaValue::String(value.into()))
                .collect::<Vec<_>>()
        );
        if agent == &target {
            assert_eq!(read.fork, Some(receipt.clone()));
            assert_eq!(read.invocation_key, receipt.invocation_key);
            assert!(matches!(
                read.expiry_policy.and_then(|policy| policy.kind),
                Some(stream_session_expiry_policy::Kind::TtlSeconds(3_600))
            ));
            assert!(read.expiry_deadline_millis.is_some());
        }
    }
    // A session is ready when its invocation has prepared its slots. The worker service reads
    // with `WaitReady` before it appends, because an append does not wait for the preparation.
    let wait_ready = |agent: AgentId, session: String| {
        let mut client = executor.client.clone();
        let request = ReadStreamSlotRequest {
            route_scope: "[\"environment\",\"1\",\"route\"]".into(),
            agent_id: Some(agent.into()),
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(AuthCtx::System.into()),
            session,
            slot: "input".into(),
            expected_method: "echo".into(),
            admission: StreamSlotReadAdmission::WaitReady as i32,
            ..Default::default()
        };
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let response = client
                    .read_stream_slot(request)
                    .await?
                    .into_inner()
                    .message()
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("the read returned no message"))?;
                let Some(read_stream_slot_response::Result::Success(ready)) = response.result
                else {
                    anyhow::bail!("{response:?}");
                };
                anyhow::Ok(ready)
            })
            .await
            .map_err(|_| anyhow::anyhow!("the session of {agent} never became ready"))?
        }
    };
    // The session of a fork target is ready when the copy of the source invocation is prepared.
    let ready = wait_ready(target, session.clone()).await?;
    assert!(!ready.queued);
    let nested_target = fresh_fork_target(&source).agent_id;
    let mut nested = request.clone();
    nested.source_agent_id = Some(target.into());
    nested.target_agent_id = Some(nested_target.into());
    nested.source_path = "/source/nested-input".into();
    let nested_created = executor
        .client
        .clone()
        .fork_stream_slot(nested.clone())
        .await?
        .into_inner();
    let Some(fork_stream_slot_response::Result::Success(nested_created)) = nested_created.result
    else {
        anyhow::bail!("{nested_created:?}");
    };
    assert!(!nested_created.replayed);
    assert_ne!(nested_created.invocation_key, receipt.invocation_key);
    let nested_replayed = executor
        .client
        .clone()
        .fork_stream_slot(nested)
        .await?
        .into_inner();
    let Some(fork_stream_slot_response::Result::Success(nested_replayed)) = nested_replayed.result
    else {
        anyhow::bail!("{nested_replayed:?}");
    };
    assert!(nested_replayed.replayed);
    assert_eq!(
        nested_replayed.invocation_key,
        nested_created.invocation_key
    );

    let mut conflict = request.clone();
    conflict.sub_offset = 1;
    let rejected = executor
        .client
        .clone()
        .fork_stream_slot(conflict)
        .await?
        .into_inner();
    assert!(
        matches!(rejected.result, Some(fork_stream_slot_response::Result::Rejected(ref rejection)) if rejection.reason == Reason::Conflict as i32)
    );
    let mut over_count = request.clone();
    over_count.target_agent_id = Some(fresh_fork_target(&source).agent_id.into());
    let rejected = executor
        .client
        .clone()
        .fork_stream_slot(over_count.clone())
        .await?
        .into_inner();
    assert!(
        matches!(rejected.result, Some(fork_stream_slot_response::Result::Rejected(ref rejection)) if rejection.reason == Reason::Conflict as i32),
        "{rejected:?}"
    );
    over_count.max_forks_per_session = 2;
    over_count.max_forks_per_second = 0;
    let rejected = executor
        .client
        .clone()
        .fork_stream_slot(over_count)
        .await?
        .into_inner();
    assert!(
        matches!(rejected.result, Some(fork_stream_slot_response::Result::Rejected(ref rejection)) if rejection.reason == Reason::RateLimited as i32 && rejection.retry_after_seconds > 0),
        "{rejected:?}"
    );

    // Invalid expiry policies must not reserve the target or consume admission.
    let overflow_target = fresh_fork_target(&source).agent_id;
    let mut overflowing = request.clone();
    overflowing.target_agent_id = Some(overflow_target.into());
    overflowing.max_forks_per_session = 2;
    overflowing.expiry_policy = Some(StreamSessionExpiryPolicy {
        kind: Some(stream_session_expiry_policy::Kind::TtlSeconds(
            10_000_000_000_000_000,
        )),
    });
    let rejected = executor
        .client
        .clone()
        .fork_stream_slot(overflowing)
        .await?
        .into_inner();
    assert!(matches!(
        rejected.result,
        Some(fork_stream_slot_response::Result::Rejected(_))
    ));
    let mut valid_after_rejection = request.clone();
    valid_after_rejection.target_agent_id = Some(overflow_target.into());
    valid_after_rejection.max_forks_per_session = 2;
    valid_after_rejection.expiry_policy = Some(StreamSessionExpiryPolicy {
        kind: Some(stream_session_expiry_policy::Kind::TtlSeconds(60)),
    });
    let accepted = executor
        .client
        .clone()
        .fork_stream_slot(valid_after_rejection)
        .await?
        .into_inner();
    assert!(
        matches!(
            accepted.result,
            Some(fork_stream_slot_response::Result::Success(_))
        ),
        "a rejected expiry policy consumed fork admission: {accepted:?}"
    );

    // Out-of-range absolute deadlines must not reserve the target or consume admission.
    let out_of_range_target = fresh_fork_target(&source).agent_id;
    let mut out_of_range = request.clone();
    out_of_range.target_agent_id = Some(out_of_range_target.into());
    out_of_range.max_forks_per_session = 4;
    out_of_range.expiry_policy = Some(StreamSessionExpiryPolicy {
        kind: Some(stream_session_expiry_policy::Kind::ExpiresAtMillis(
            u64::MAX,
        )),
    });
    let _rejected = executor.client.clone().fork_stream_slot(out_of_range).await;
    let mut valid_after_rejection = request.clone();
    valid_after_rejection.target_agent_id = Some(out_of_range_target.into());
    valid_after_rejection.max_forks_per_session = 4;
    valid_after_rejection.expiry_policy = Some(StreamSessionExpiryPolicy {
        kind: Some(stream_session_expiry_policy::Kind::TtlSeconds(60)),
    });
    let accepted = executor
        .client
        .clone()
        .fork_stream_slot(valid_after_rejection)
        .await?
        .into_inner();
    assert!(
        matches!(
            accepted.result,
            Some(fork_stream_slot_response::Result::Success(_))
        ),
        "a rejected out-of-range absolute expiry consumed fork admission: {accepted:?}"
    );

    // An expiry that elapses during staging must not reserve the target or consume admission.
    let expiring_during_publication_target = fresh_fork_target(&source).agent_id;
    let now_millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as u64;
    let mut expires_during_publication = request.clone();
    expires_during_publication.target_agent_id = Some(expiring_during_publication_target.into());
    expires_during_publication.max_forks_per_session = 6;
    expires_during_publication.expiry_policy = Some(StreamSessionExpiryPolicy {
        kind: Some(stream_session_expiry_policy::Kind::ExpiresAtMillis(
            now_millis + 1,
        )),
    });
    let _rejected = executor
        .client
        .clone()
        .fork_stream_slot(expires_during_publication)
        .await;
    let mut valid_after_rejection = request.clone();
    valid_after_rejection.target_agent_id = Some(expiring_during_publication_target.into());
    valid_after_rejection.max_forks_per_session = 6;
    valid_after_rejection.expiry_policy = Some(StreamSessionExpiryPolicy {
        kind: Some(stream_session_expiry_policy::Kind::TtlSeconds(60)),
    });
    let accepted = executor
        .client
        .clone()
        .fork_stream_slot(valid_after_rejection)
        .await?
        .into_inner();
    assert!(
        matches!(
            accepted.result,
            Some(fork_stream_slot_response::Result::Success(_))
        ),
        "an absolute expiry that elapsed during publication reserved the target: {accepted:?}"
    );

    let expiring_target = fresh_fork_target(&source).agent_id;
    let mut expiring_request = request.clone();
    expiring_request.target_agent_id = Some(expiring_target.into());
    expiring_request.max_forks_per_session = 5;
    expiring_request.expiry_policy = Some(StreamSessionExpiryPolicy {
        kind: Some(stream_session_expiry_policy::Kind::TtlSeconds(0)),
    });
    let expiring = executor
        .client
        .clone()
        .fork_stream_slot(expiring_request.clone())
        .await?
        .into_inner();
    let Some(fork_stream_slot_response::Result::Success(expiring)) = expiring.result else {
        anyhow::bail!("{expiring:?}");
    };
    assert_ne!(expiring.invocation_key, created.invocation_key);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let read = executor
                .client
                .clone()
                .read_stream_slot(ReadStreamSlotRequest {
                    route_scope: "[\"environment\",\"1\",\"route\"]".into(),
                    agent_id: Some(expiring_target.into()),
                    environment_id: Some(component.environment_id.into()),
                    auth_ctx: Some(AuthCtx::System.into()),
                    session: session.clone(),
                    slot: "input".into(),
                    expected_method: "echo".into(),
                    admission: StreamSlotReadAdmission::Head as i32,
                    ..Default::default()
                })
                .await?
                .into_inner()
                .message()
                .await?
                .unwrap();
            if matches!(
                read.result,
                Some(read_stream_slot_response::Result::NotFound(_))
            ) {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("fork target did not expire"))??;
    let retry_after_target_expiry = executor
        .client
        .clone()
        .fork_stream_slot(expiring_request)
        .await?
        .into_inner();
    assert!(
        matches!(retry_after_target_expiry.result, Some(fork_stream_slot_response::Result::Rejected(ref rejection)) if rejection.reason == Reason::NotFound as i32),
        "an expired target receipt must not be replayed: {retry_after_target_expiry:?}"
    );

    // The agent starts one invocation at a time, and the open input of `session` keeps its
    // `echo` running, so a later session of `source` stays queued and has no prepared slots.
    // A following session that must start therefore runs on an agent of its own.
    let concurrent_source = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "export-fork-concurrent"),
        )
        .await?;
    let concurrent_session = Uuid::new_v4().to_string();
    let input = schema_value_to_proto_with_streams(
        SchemaValue::Record {
            fields: vec![SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
                0u64,
            ))],
        },
        |stream| stream.take_host_endpoint::<u64>(),
    )
    .map_err(anyhow::Error::msg)?;
    let created = executor
        .client
        .clone()
        .create_stream_session(CreateStreamSessionRequest {
            route_scope: "[\"environment\",\"1\",\"route\"]".into(),
            public_session_id: concurrent_session.clone(),
            expiry_policy: None,
            creation_intent: StreamSessionCreationIntent::ExplicitPut as i32,
            invocation: Some(InvocationStart {
                target: Some(crate::agent::id_target(&concurrent_source)),
                constructor: None,
                component_id: None,
                environment_id: Some(component.environment_id.into()),
                auth_ctx: Some(AuthCtx::System.into()),
                component_owner_account_id: Some(component.account_id.into()),
                idempotency_key: Some(IdempotencyKey::new(concurrent_session.clone()).into()),
                method_name: Some("echo".into()),
                input: Some(input),
                caller: Some(callers::anonymous().into()),
                ..Default::default()
            }),
        })
        .await?
        .into_inner();
    assert!(matches!(
        created.result,
        Some(create_stream_session_response::Result::Success(_))
    ));
    wait_ready(concurrent_source.agent_id, concurrent_session.clone()).await?;
    let mut concurrent_append = append(&concurrent_source.agent_id, "concurrent");
    concurrent_append.session = concurrent_session.clone();
    let accepted = executor
        .client
        .clone()
        .append_to_stream_slot(concurrent_append)
        .await?
        .into_inner();
    assert!(matches!(
        accepted.result,
        Some(append_to_stream_slot_response::Result::Accepted(_))
    ));
    let concurrent_request = |target: AgentId| ForkStreamSlotRequest {
        route_scope: "[\"environment\",\"1\",\"route\"]".into(),
        source_agent_id: Some(concurrent_source.agent_id.into()),
        target_agent_id: Some(target.into()),
        environment_id: Some(component.environment_id.into()),
        auth_ctx: Some(AuthCtx::System.into()),
        session: concurrent_session.clone(),
        slot: "input".into(),
        expected_method: "echo".into(),
        source_path: "/source/input".into(),
        max_forks_per_session: 1,
        max_forks_per_second: 100,
        max_copied_bytes: 64 * 1024 * 1024,
        caller: Some(callers::anonymous().into()),
        ..Default::default()
    };
    let new_target = || anyhow::Ok(fresh_fork_target(&concurrent_source).agent_id);
    let left = concurrent_request(new_target()?);
    let right = concurrent_request(new_target()?);
    let mut left_client = executor.client.clone();
    let mut right_client = executor.client.clone();
    let (left, right) = tokio::join!(
        left_client.fork_stream_slot(left),
        right_client.fork_stream_slot(right)
    );
    let results = [left?.into_inner(), right?.into_inner()];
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
            .filter(|response| matches!(response.result, Some(fork_stream_slot_response::Result::Rejected(ref rejection)) if rejection.reason == Reason::Conflict as i32))
            .count(),
        1,
        "{results:?}"
    );

    // The open input of `session` keeps `source` busy, so this session stays queued until it
    // expires. Its invocation never starts, so the expiry requests the cancellation of the
    // invocation and has no streams to cancel.
    let expired_session = Uuid::new_v4().to_string();
    let input = schema_value_to_proto_with_streams(
        SchemaValue::Record {
            fields: vec![SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
                0u64,
            ))],
        },
        |stream| stream.take_host_endpoint::<u64>(),
    )
    .map_err(anyhow::Error::msg)?;
    let expired_request = CreateStreamSessionRequest {
        route_scope: "[\"environment\",\"1\",\"route\"]".into(),
        public_session_id: expired_session.clone(),
        expiry_policy: Some(StreamSessionExpiryPolicy {
            kind: Some(stream_session_expiry_policy::Kind::TtlSeconds(0)),
        }),
        creation_intent: StreamSessionCreationIntent::ExplicitPut as i32,
        invocation: Some(InvocationStart {
            target: Some(crate::agent::id_target(&source)),
            constructor: None,
            component_id: None,
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(AuthCtx::System.into()),
            component_owner_account_id: Some(component.account_id.into()),
            idempotency_key: Some(IdempotencyKey::new(expired_session.clone()).into()),
            method_name: Some("echo".into()),
            input: Some(input),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        }),
    };
    let first = executor
        .client
        .clone()
        .create_stream_session(expired_request.clone())
        .await?
        .into_inner();
    let Some(create_stream_session_response::Result::Success(first)) = first.result else {
        anyhow::bail!("{first:?}");
    };
    let first_key: golem_common::model::InvocationId = first.invocation_key.unwrap().into();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let expired = executor
                .get_oplog(&source, OplogIndex::INITIAL)
                .await?
                .iter()
                .any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::StreamSession(session)
                    if matches!(
                        StreamSessionRecord::from_value(session.record.value()).unwrap(),
                        StreamSessionRecord::Expired(ref record)
                            if record.session_key == first_key
                    ))
                });
            if expired {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("scheduled stream expiry was not committed"))??;
    let expiry_records = executor
        .get_oplog(&source, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter_map(|entry| {
            let PublicOplogEntry::StreamSession(session) = &entry.entry else {
                return None;
            };
            StreamSessionRecord::from_value(session.record.value()).ok()
        })
        .collect::<Vec<_>>();
    assert!(expiry_records.iter().any(|record| {
        matches!(record, StreamSessionRecord::CancelRequested(record)
            if record.session_key.idempotency_key() == &first_key)
    }));
    assert!(!expiry_records.iter().any(|record| {
        matches!(record, StreamSessionRecord::Prepared(record) if record.session_key == first_key)
            || matches!(record, StreamSessionRecord::ConsumerCancelIntent(record)
                if record.consumer_invocation == first_key)
    }));
    let expired = executor
        .client
        .clone()
        .read_stream_slot(ReadStreamSlotRequest {
            route_scope: "[\"environment\",\"1\",\"route\"]".into(),
            agent_id: Some(source.agent_id.into()),
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(AuthCtx::System.into()),
            session: expired_session.clone(),
            slot: "input".into(),
            expected_method: "echo".into(),
            admission: StreamSlotReadAdmission::Head as i32,
            ..Default::default()
        })
        .await?
        .into_inner()
        .message()
        .await?
        .unwrap();
    assert!(matches!(
        expired.result,
        Some(read_stream_slot_response::Result::NotFound(_))
    ));
    let recreated = executor
        .client
        .clone()
        .create_stream_session(expired_request)
        .await?
        .into_inner();
    let Some(create_stream_session_response::Result::Success(recreated)) = recreated.result else {
        anyhow::bail!("{recreated:?}");
    };
    assert_ne!(recreated.invocation_key, first.invocation_key);

    let restart_session = Uuid::new_v4().to_string();
    let input = schema_value_to_proto_with_streams(
        SchemaValue::Record {
            fields: vec![SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
                0u64,
            ))],
        },
        |stream| stream.take_host_endpoint::<u64>(),
    )
    .map_err(anyhow::Error::msg)?;
    let created_before_restart = executor
        .client
        .clone()
        .create_stream_session(CreateStreamSessionRequest {
            route_scope: "[\"environment\",\"1\",\"route\"]".into(),
            public_session_id: restart_session.clone(),
            expiry_policy: Some(StreamSessionExpiryPolicy {
                kind: Some(stream_session_expiry_policy::Kind::TtlSeconds(1)),
            }),
            creation_intent: StreamSessionCreationIntent::ExplicitPut as i32,
            invocation: Some(InvocationStart {
                target: Some(crate::agent::id_target(&source)),
                constructor: None,
                component_id: None,
                environment_id: Some(component.environment_id.into()),
                auth_ctx: Some(AuthCtx::System.into()),
                component_owner_account_id: Some(component.account_id.into()),
                idempotency_key: Some(IdempotencyKey::new(restart_session).into()),
                method_name: Some("echo".into()),
                input: Some(input),
                caller: Some(callers::anonymous().into()),
                ..Default::default()
            }),
        })
        .await?
        .into_inner();
    let Some(create_stream_session_response::Result::Success(created_before_restart)) =
        created_before_restart.result
    else {
        anyhow::bail!("{created_before_restart:?}");
    };
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    let executor = start_with_local_resume(deps, &context, false).await?;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let expired = executor
                .get_oplog(&source, OplogIndex::INITIAL)
                .await?
                .iter()
                .any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::StreamSession(session)
                    if matches!(
                        StreamSessionRecord::from_value(session.record.value()).unwrap(),
                        StreamSessionRecord::Expired(ref record)
                            if Some(record.session_key)
                                == created_before_restart.invocation_key.map(Into::into)
                    ))
                });
            if expired {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("scheduled stream expiry did not recover after restart"))??;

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
    use golem_api_grpc::proto::golem::worker::InvocationStart;
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        AppendToStreamSlotRequest, ExternalStreamProducer, ReadStreamSlotRequest,
        StreamSessionExpiryPolicy, StreamSlotReadAdmission, TypedStreamSlotItems,
        append_to_stream_slot_request, append_to_stream_slot_response,
        create_stream_session_response, read_stream_slot_response, stream_session_expiry_policy,
    };
    use golem_common::schema::{schema_value_to_proto_with_streams, stream::SchemaValueStream};
    use golem_worker_executor::services::golem_config::OplogConfig;
    use golem_worker_executor_test_utils::{
        agent_oplog_length, archived_oplog_chunks, start_with_oplog_config,
    };
    use prost::Message;
    use uuid::Uuid;

    // Commits move the oplog to the compressed archive at level 1 once 32 entries are pending,
    // after the session is created and read.
    let oplog_config = || OplogConfig {
        indexed_storage_layers: 2,
        blob_storage_layers: 0,
        entry_count_limit: 32,
        ..Default::default()
    };
    let context = TestContext::new(last_unique_id);
    let executor = start_with_oplog_config(deps, &context, Some(oplog_config())).await?;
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
    let session = Uuid::new_v4().to_string();
    let input = schema_value_to_proto_with_streams(
        SchemaValue::Record {
            fields: vec![SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
                0u64,
            ))],
        },
        |stream| stream.take_host_endpoint::<u64>(),
    )
    .map_err(anyhow::Error::msg)?;
    let created = executor
        .client
        .clone()
        .create_stream_session(CreateStreamSessionRequest {
            route_scope: "[\"environment\",\"1\",\"route\"]".into(),
            public_session_id: session.clone(),
            expiry_policy: Some(StreamSessionExpiryPolicy {
                kind: Some(stream_session_expiry_policy::Kind::TtlSeconds(3_600)),
            }),
            creation_intent: StreamSessionCreationIntent::ExplicitPut as i32,
            invocation: Some(InvocationStart {
                target: Some(crate::agent::id_target(&source)),
                environment_id: Some(component.environment_id.into()),
                auth_ctx: Some(AuthCtx::System.into()),
                component_owner_account_id: Some(component.account_id.into()),
                idempotency_key: Some(IdempotencyKey::new(session.clone()).into()),
                method_name: Some("echo".into()),
                input: Some(input),
                caller: Some(callers::anonymous().into()),
                ..Default::default()
            }),
        })
        .await?
        .into_inner();
    let Some(create_stream_session_response::Result::Success(_)) = created.result else {
        anyhow::bail!("{created:?}");
    };
    let read = |executor: &TestWorkerExecutor, admission: StreamSlotReadAdmission| {
        let mut client = executor.client.clone();
        let request = ReadStreamSlotRequest {
            route_scope: "[\"environment\",\"1\",\"route\"]".into(),
            agent_id: Some(source.agent_id.into()),
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(AuthCtx::System.into()),
            session: session.clone(),
            slot: "input".into(),
            expected_method: "echo".into(),
            max_items: 0,
            max_bytes: 1_000_000,
            admission: admission as i32,
            ..Default::default()
        };
        async move {
            let response = client
                .read_stream_slot(request)
                .await?
                .into_inner()
                .message()
                .await?
                .ok_or_else(|| anyhow::anyhow!("the read returned no message"))?;
            let Some(read_stream_slot_response::Result::Success(read)) = response.result else {
                anyhow::bail!("{response:?}");
            };
            anyhow::Ok(read)
        }
    };
    // The `echo` invocation prepares the session after it is created, and only a `WaitReady` read
    // waits for that preparation.
    let head = read(&executor, StreamSlotReadAdmission::WaitReady).await?;
    assert!(head.writable, "the pending session accepts external writes");
    assert!(
        archived_oplog_chunks(deps, &context, &source, 1)
            .await?
            .is_empty(),
        "the session is read first while its whole oplog is in the primary oplog"
    );

    let mut sequence = 0;
    let mut append = async |executor: &TestWorkerExecutor| -> anyhow::Result<()> {
        let value = golem_schema::proto::golem::schema::SchemaValue::try_from(SchemaValue::String(
            format!("change-{sequence}"),
        ))
        .map_err(anyhow::Error::msg)?
        .encode_to_vec();
        let response = executor
            .client
            .clone()
            .append_to_stream_slot(AppendToStreamSlotRequest {
                route_scope: "[\"environment\",\"1\",\"route\"]".into(),
                agent_id: Some(source.agent_id.into()),
                environment_id: Some(component.environment_id.into()),
                auth_ctx: Some(AuthCtx::System.into()),
                session: session.clone(),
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
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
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
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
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
    drop(executor);
    let executor = start_with_oplog_config(deps, &context, Some(oplog_config())).await?;
    let head = read(&executor, StreamSlotReadAdmission::Head).await?;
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
    use golem_api_grpc::proto::golem::worker::InvocationStart;
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        AppendToStreamSlotRequest, ExternalStreamProducer, ReadStreamSlotRequest,
        StreamSessionExpiryPolicy, StreamSlotReadAdmission, TypedStreamSlotItems,
        append_to_stream_slot_request, append_to_stream_slot_response,
        create_stream_session_response, read_stream_slot_response, stream_session_expiry_policy,
    };
    use golem_common::schema::{schema_value_to_proto_with_streams, stream::SchemaValueStream};
    use prost::Message;
    use uuid::Uuid;

    let context = TestContext::new(last_unique_id);
    let executor = start_with_local_resume(deps, &context, false).await?;
    let component = executor
        .component_dep(&context.default_environment_id, component)
        .store()
        .await?;
    let source = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "expiry-refresh-coalescing"),
        )
        .await?;
    let session = Uuid::new_v4().to_string();
    let input = schema_value_to_proto_with_streams(
        SchemaValue::Record {
            fields: vec![SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
                0u64,
            ))],
        },
        |stream| stream.take_host_endpoint::<u64>(),
    )
    .map_err(anyhow::Error::msg)?;
    let created = executor
        .client
        .clone()
        .create_stream_session(CreateStreamSessionRequest {
            route_scope: "[\"environment\",\"1\",\"route\"]".into(),
            public_session_id: session.clone(),
            expiry_policy: Some(StreamSessionExpiryPolicy {
                kind: Some(stream_session_expiry_policy::Kind::TtlSeconds(30)),
            }),
            creation_intent: StreamSessionCreationIntent::ExplicitPut as i32,
            invocation: Some(InvocationStart {
                target: Some(crate::agent::id_target(&source)),
                constructor: None,
                component_id: None,
                environment_id: Some(component.environment_id.into()),
                auth_ctx: Some(AuthCtx::System.into()),
                component_owner_account_id: Some(component.account_id.into()),
                idempotency_key: Some(IdempotencyKey::new(session.clone()).into()),
                method_name: Some("echo".into()),
                input: Some(input),
                caller: Some(callers::anonymous().into()),
                ..Default::default()
            }),
        })
        .await?
        .into_inner();
    let Some(create_stream_session_response::Result::Success(created)) = created.result else {
        anyhow::bail!("{created:?}");
    };
    let initial_deadline = created.expiry_deadline_millis.unwrap();
    let session_key: golem_common::model::InvocationId = created.invocation_key.unwrap().into();
    let read = |admission, invocation_key| ReadStreamSlotRequest {
        route_scope: "[\"environment\",\"1\",\"route\"]".into(),
        agent_id: Some(source.agent_id.into()),
        environment_id: Some(component.environment_id.into()),
        auth_ctx: Some(AuthCtx::System.into()),
        session: session.clone(),
        slot: "input".into(),
        expected_method: "echo".into(),
        max_items: 0,
        max_bytes: 1_000_000,
        admission,
        invocation_key,
        ..Default::default()
    };

    tokio::time::sleep(std::time::Duration::from_millis(3_100)).await;
    for request in [
        read(StreamSlotReadAdmission::Head as i32, None),
        read(
            StreamSlotReadAdmission::Continuation as i32,
            created.invocation_key,
        ),
    ] {
        let response = executor
            .client
            .clone()
            .read_stream_slot(request)
            .await?
            .into_inner()
            .message()
            .await?
            .unwrap();
        let Some(read_stream_slot_response::Result::Success(response)) = response.result else {
            anyhow::bail!("{response:?}");
        };
        assert_eq!(response.expiry_deadline_millis, Some(initial_deadline));
    }

    let touched = executor
        .client
        .clone()
        .read_stream_slot(read(
            StreamSlotReadAdmission::TouchingOriginGet as i32,
            None,
        ))
        .await?
        .into_inner()
        .message()
        .await?
        .unwrap();
    let Some(read_stream_slot_response::Result::Success(touched)) = touched.result else {
        anyhow::bail!("{touched:?}");
    };
    let touched_deadline = touched.expiry_deadline_millis.unwrap();
    assert!(touched_deadline > initial_deadline);
    let suppressed = executor
        .client
        .clone()
        .read_stream_slot(read(
            StreamSlotReadAdmission::TouchingOriginGet as i32,
            None,
        ))
        .await?
        .into_inner()
        .message()
        .await?
        .unwrap();
    let Some(read_stream_slot_response::Result::Success(suppressed)) = suppressed.result else {
        anyhow::bail!("{suppressed:?}");
    };
    assert_eq!(suppressed.expiry_deadline_millis, Some(touched_deadline));

    let append = AppendToStreamSlotRequest {
        route_scope: "[\"environment\",\"1\",\"route\"]".into(),
        agent_id: Some(source.agent_id.into()),
        environment_id: Some(component.environment_id.into()),
        auth_ctx: Some(AuthCtx::System.into()),
        session,
        slot: "input".into(),
        expected_method: "echo".into(),
        payload: Some(append_to_stream_slot_request::Payload::Values(
            TypedStreamSlotItems {
                values: vec![
                    golem_schema::proto::golem::schema::SchemaValue::try_from(SchemaValue::String(
                        "refresh".into(),
                    ))
                    .unwrap()
                    .encode_to_vec(),
                ],
            },
        )),
        producer: Some(ExternalStreamProducer {
            id: "writer".into(),
            epoch: 0,
            sequence: 0,
        }),
        ..Default::default()
    };
    tokio::time::sleep(std::time::Duration::from_millis(3_100)).await;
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

    tokio::time::sleep(std::time::Duration::from_millis(3_100)).await;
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
    let context = TestContext::new(last_unique_id);
    let checkpoint = Arc::new(tokio::sync::Notify::new());
    let executor = start_with_resume_checkpoint(
        deps,
        &context,
        false,
        Some(checkpoint.clone()),
        TestExecutorOverrides::default(),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let source = agent_key!("GolemHostApi", "fork-crash");
    let source_id = executor.start_agent(&component.id, source.clone()).await?;
    let key = IdempotencyKey::fresh();
    // The account that starts the forking invocation, also on its retry.
    let account = callers::account(golem_common::model::account::AccountId::new());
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
    tokio::select! {
        _ = checkpoint.notified() => {}
        result = &mut invocation => anyhow::bail!("fork returned before checkpoint: {result:?}"),
    }
    let (cursor, before) = executor
        .get_workers_metadata(
            &component.environment_id,
            &AgentTypeName("GolemHostApi".to_string()),
            None,
            ScanCursor::default(),
            100,
            true,
        )
        .await?;
    assert!(cursor.is_none());
    assert_eq!(before.len(), 2);
    let child = before
        .iter()
        .find(|agent| agent.agent_id != source_id.agent_id)
        .unwrap()
        .agent_id;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    invocation.abort();
    let _ = invocation.await;
    drop(executor);

    let executor = start_with_local_resume(deps, &context, false).await?;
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
    let (cursor, after) = executor
        .get_workers_metadata(
            &component.environment_id,
            &AgentTypeName("GolemHostApi".to_string()),
            None,
            ScanCursor::default(),
            100,
            true,
        )
        .await?;
    assert!(cursor.is_none());
    assert_eq!(after.len(), 2, "recovery must not create a second child");
    assert!(after.iter().any(|agent| agent.agent_id == child));
    let child_requests = executor
        .stored_oplog(&child)
        .await
        .into_iter()
        .filter_map(|entry| match entry {
            golem_common::model::oplog::OplogEntry::Create { parameters, .. } => {
                Some(parameters.create_request)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(child_requests.len(), 1);
    assert_eq!(
        child_requests[0].kind,
        golem_common::model::oplog::CreateRequestKind::Fork
    );
    assert_eq!(child_requests[0].idempotency_key, None);
    let source_fingerprint = executor.get_worker_metadata(&source_id).await?.fingerprint;
    assert_eq!(
        child_requests[0].caller,
        golem_common::model::caller::Caller {
            immediate: callers::agent_in(
                source_id.agent_id,
                source.agent_type.clone(),
                source_fingerprint,
                source_id.environment_id
            )
            .immediate,
            ..account
        },
        "the child records the account that started the fork and the forking agent"
    );
    let result = executor
        .invoke_and_await_agent(&component, &source, "self_fork_result", data_value!())
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(result, Ok("original".to_string()));
    let (_, fresh) = executor
        .get_workers_metadata(
            &component.environment_id,
            &AgentTypeName("GolemHostApi".to_string()),
            None,
            ScanCursor::default(),
            100,
            true,
        )
        .await?;
    assert_eq!(
        fresh.len(),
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
    let executor = start_with_resume_checkpoint_and_fork_owner(
        deps,
        &context,
        false,
        None,
        TestExecutorOverrides::default(),
        Some(context.account_id),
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
    let account = callers::account(golem_common::model::account::AccountId::new());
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
    assert!(cursor.is_none());
    assert_eq!(agents.len(), 2);
    let child = agents
        .iter()
        .find(|agent| agent.agent_id != source_id.agent_id)
        .unwrap()
        .agent_id;
    let child_requests = executor
        .stored_oplog(&child)
        .await
        .into_iter()
        .filter_map(|entry| match entry {
            golem_common::model::oplog::OplogEntry::Create { parameters, .. } => {
                Some(parameters.create_request)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(child_requests.len(), 1);
    assert_eq!(
        child_requests[0].kind,
        golem_common::model::oplog::CreateRequestKind::Fork
    );
    let source_fingerprint = executor.get_worker_metadata(&source_id).await?.fingerprint;
    assert_eq!(
        child_requests[0].caller,
        golem_common::model::caller::Caller {
            immediate: callers::agent_in(
                source_id.agent_id,
                source.agent_type.clone(),
                source_fingerprint,
                source_id.environment_id
            )
            .immediate,
            ..account
        },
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
    let context = TestContext::new(last_unique_id);
    let executor = start_with_local_resume(deps, &context, false).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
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
    assert!(cursor.is_none());
    assert_eq!(agents.len(), 4);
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
    use golem_api_grpc::proto::golem::worker::InvocationStart;
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        ForkStreamSlotRequest, StreamSessionExpiryPolicy, create_stream_session_response,
        fork_stream_slot_rejection::Reason, fork_stream_slot_response,
        stream_session_expiry_policy,
    };
    use golem_common::schema::{schema_value_to_proto_with_streams, stream::SchemaValueStream};
    use golem_worker_executor::filesystem_snapshot_testing::with_snapshot_store;
    use golem_worker_executor::services::golem_config::{
        FilesystemSnapshotUploadConfig, SnapshotPolicy,
    };
    use uuid::Uuid;
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
    let executor = start_with_local_resume_and(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
            })),
            filesystem_snapshot_store: Some((
                store.clone(),
                FilesystemSnapshotUploadConfig::default(),
            )),
            ..TestExecutorOverrides::default()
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
    let session = Uuid::new_v4().to_string();
    let input = schema_value_to_proto_with_streams(
        SchemaValue::Record {
            fields: vec![SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
                0u64,
            ))],
        },
        |stream| stream.take_host_endpoint::<u64>(),
    )
    .map_err(anyhow::Error::msg)?;
    let created = executor
        .client
        .clone()
        .create_stream_session(CreateStreamSessionRequest {
            route_scope: "[\"environment\",\"1\",\"route\"]".into(),
            public_session_id: session.clone(),
            expiry_policy: Some(StreamSessionExpiryPolicy {
                kind: Some(stream_session_expiry_policy::Kind::TtlSeconds(3_600)),
            }),
            creation_intent: StreamSessionCreationIntent::ExplicitPut as i32,
            invocation: Some(InvocationStart {
                target: Some(crate::agent::id_target(&source)),
                constructor: None,
                component_id: None,
                environment_id: Some(component.environment_id.into()),
                auth_ctx: Some(AuthCtx::System.into()),
                component_owner_account_id: Some(component.account_id.into()),
                idempotency_key: Some(IdempotencyKey::new(session.clone()).into()),
                method_name: Some("echo".into()),
                input: Some(input),
                caller: Some(callers::anonymous().into()),
                ..Default::default()
            }),
        })
        .await?
        .into_inner();
    let Some(create_stream_session_response::Result::Success(_)) = created.result else {
        anyhow::bail!("{created:?}");
    };
    let request = ForkStreamSlotRequest {
        route_scope: "[\"environment\",\"1\",\"route\"]".into(),
        source_agent_id: Some(source.agent_id.into()),
        target_agent_id: Some(target.into()),
        environment_id: Some(component.environment_id.into()),
        auth_ctx: Some(AuthCtx::System.into()),
        session: session.clone(),
        slot: "input".into(),
        expected_method: "echo".into(),
        source_path: "/source/input".into(),
        initial_content: br#"["fork-initial"]"#.to_vec(),
        max_forks_per_session: 1,
        max_forks_per_second: 100,
        max_copied_bytes: 64 * 1024 * 1024,
        caller: Some(callers::anonymous().into()),
        ..Default::default()
    };
    let mut too_large = request.clone();
    too_large.max_copied_bytes = 0;

    let rejected = executor
        .client
        .clone()
        .fork_stream_slot(too_large)
        .await?
        .into_inner();
    let copies_after_the_rejection = store.copy_count();
    let held = store.hold_next_copy();
    let fork = || {
        let (mut client, request) = (executor.client.clone(), request.clone());
        async move { client.fork_stream_slot(request).await }
    };
    let (first, second, ()) = tokio::join!(fork(), fork(), async move {
        let polls = futures::StreamExt::then(
            futures::StreamExt::take(futures::stream::repeat(()), 600),
            |()| async {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                held.name().is_some()
            },
        );
        futures::StreamExt::any(polls, |started| async move { started }).await;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        held.release();
    });
    let succeeded = |response: Result<
        tonic::Response<golem_api_grpc::proto::golem::workerexecutor::v1::ForkStreamSlotResponse>,
        tonic::Status,
    >| {
        matches!(
            response.map(|response| response.into_inner().result),
            Ok(Some(fork_stream_slot_response::Result::Success(_)))
        )
    };

    assert!(
        matches!(rejected.result, Some(fork_stream_slot_response::Result::Rejected(ref rejection)) if rejection.reason == Reason::TooLarge as i32),
        "{rejected:?}"
    );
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
    let context = TestContext::new(last_unique_id);
    let executor = start_with_local_resume(deps, &context, false).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let key = agent_key!("Counter", "fork-source");
    let source = executor.start_agent(&component.id, key.clone()).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &key, "increment", data_value!())
            .await?
            .into_typed::<u32>()?,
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
                .invoke_and_await_agent(&component, &key, "increment", data_value!())
                .await?
                .into_typed::<u32>()?,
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

fn expiring_session_request(
    component: &golem_common::model::component::ComponentDto,
    agent: &OwnedAgentId,
    session: &str,
    ttl_seconds: u64,
) -> anyhow::Result<CreateStreamSessionRequest> {
    use golem_api_grpc::proto::golem::worker::InvocationStart;
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        StreamSessionExpiryPolicy, stream_session_expiry_policy,
    };
    use golem_common::schema::{schema_value_to_proto_with_streams, stream::SchemaValueStream};
    let input = schema_value_to_proto_with_streams(
        SchemaValue::Record {
            fields: vec![SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
                0u64,
            ))],
        },
        |stream| stream.take_host_endpoint::<u64>(),
    )
    .map_err(anyhow::Error::msg)?;
    Ok(CreateStreamSessionRequest {
        route_scope: "[\"environment\",\"1\",\"route\"]".into(),
        public_session_id: session.to_owned(),
        expiry_policy: Some(StreamSessionExpiryPolicy {
            kind: Some(stream_session_expiry_policy::Kind::TtlSeconds(ttl_seconds)),
        }),
        creation_intent: StreamSessionCreationIntent::ExplicitPut as i32,
        invocation: Some(InvocationStart {
            target: Some(crate::agent::id_target(agent)),
            constructor: None,
            component_id: None,
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(AuthCtx::System.into()),
            component_owner_account_id: Some(component.account_id.into()),
            idempotency_key: Some(IdempotencyKey::new(session.to_owned()).into()),
            method_name: Some("echo".into()),
            input: Some(input),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        }),
    })
}

async fn wait_session_ready(
    executor: &TestWorkerExecutor,
    component: &golem_common::model::component::ComponentDto,
    agent: AgentId,
    session: &str,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        ReadStreamSlotRequest, StreamSlotReadAdmission, read_stream_slot_response,
    };
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        executor
            .client
            .clone()
            .read_stream_slot(ReadStreamSlotRequest {
                route_scope: "[\"environment\",\"1\",\"route\"]".into(),
                agent_id: Some(agent.into()),
                environment_id: Some(component.environment_id.into()),
                auth_ctx: Some(AuthCtx::System.into()),
                session: session.to_owned(),
                slot: "input".into(),
                expected_method: "echo".into(),
                admission: StreamSlotReadAdmission::WaitReady as i32,
                ..Default::default()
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

async fn stream_session_records(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
) -> anyhow::Result<Vec<StreamSessionRecord>> {
    Ok(executor
        .get_oplog(agent, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter_map(|entry| {
            let PublicOplogEntry::StreamSession(session) = &entry.entry else {
                return None;
            };
            StreamSessionRecord::from_value(session.record.value()).ok()
        })
        .collect())
}

async fn wait_session_expired(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    key: golem_common::model::InvocationId,
) -> anyhow::Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if stream_session_records(executor, agent).await?.iter().any(|record| {
                matches!(record, StreamSessionRecord::Expired(record) if record.session_key == key)
            }) {
                return anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the expiry was not committed"))?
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
    use golem_api_grpc::proto::golem::workerexecutor::v1::create_stream_session_response;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_local_resume(deps, &context, true).await?;
    let component = executor
        .component_dep(&context.default_environment_id, component)
        .store()
        .await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "expiry-after-start"),
        )
        .await?;
    let session = uuid::Uuid::new_v4().to_string();
    let created = executor
        .client
        .clone()
        .create_stream_session(expiring_session_request(&component, &agent, &session, 3)?)
        .await?
        .into_inner();
    let Some(create_stream_session_response::Result::Success(created)) = created.result else {
        anyhow::bail!("{created:?}");
    };
    let key: golem_common::model::InvocationId = created.invocation_key.unwrap().into();
    wait_session_ready(&executor, &component, agent.agent_id, &session).await?;
    wait_session_expired(&executor, &agent, key).await?;
    let records = stream_session_records(&executor, &agent).await?;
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
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        AppendToStreamSlotRequest, append_to_stream_slot_response, create_stream_session_response,
    };
    use golem_common::model::oplog::PublicAgentInvocation;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_local_resume(deps, &context, true).await?;
    let component = executor
        .component_dep(&context.default_environment_id, component)
        .store()
        .await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!("DurableStreamAgent", "expiry-while-queued"),
        )
        .await?;
    let busy = uuid::Uuid::new_v4().to_string();
    let created = executor
        .client
        .clone()
        .create_stream_session(expiring_session_request(&component, &agent, &busy, 3_600)?)
        .await?
        .into_inner();
    let Some(create_stream_session_response::Result::Success(busy_created)) = created.result else {
        anyhow::bail!("{created:?}");
    };
    let busy_key: golem_common::model::InvocationId = busy_created.invocation_key.unwrap().into();
    wait_session_ready(&executor, &component, agent.agent_id, &busy).await?;
    let queued = uuid::Uuid::new_v4().to_string();
    let created = executor
        .client
        .clone()
        .create_stream_session(expiring_session_request(&component, &agent, &queued, 0)?)
        .await?
        .into_inner();
    let Some(create_stream_session_response::Result::Success(queued_created)) = created.result
    else {
        anyhow::bail!("{created:?}");
    };
    let queued_key: golem_common::model::InvocationId =
        queued_created.invocation_key.unwrap().into();
    wait_session_expired(&executor, &agent, queued_key).await?;
    // Close the input of the busy session, so its `echo` ends and the agent is free.
    let closed = executor
        .client
        .clone()
        .append_to_stream_slot(AppendToStreamSlotRequest {
            route_scope: "[\"environment\",\"1\",\"route\"]".into(),
            agent_id: Some(agent.agent_id.into()),
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(AuthCtx::System.into()),
            session: busy.clone(),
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
    let started = |entry: &PublicOplogEntry, key: golem_common::model::InvocationId| {
        matches!(entry, PublicOplogEntry::AgentInvocationStarted(started)
            if matches!(&started.invocation,
                PublicAgentInvocation::AgentMethodInvocation(method) if method.invocation_id == key))
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let oplog = executor.get_oplog(&agent, OplogIndex::INITIAL).await?;
            let busy_finished = oplog
                .iter()
                .any(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_)));
            let queued_resolved = oplog.iter().any(|entry| {
                started(&entry.entry, queued_key)
                    || matches!(&entry.entry, PublicOplogEntry::CancelPendingInvocation(cancel)
                        if cancel.invocation_id == queued_key)
            });
            if busy_finished && queued_resolved {
                return anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the agent did not resolve the queued session"))??;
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
