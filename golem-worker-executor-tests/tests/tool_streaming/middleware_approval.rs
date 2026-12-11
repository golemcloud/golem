// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

//! The human approval middleware holds a tool call until an authenticated, owner-bound decision
//! arrives, and dispatches it at most once.

use super::support::{
    CALLER_AGENT_TYPE, PROBE_TOOL, ProbeChain, ProbeEffectServer, QUIET_WINDOW, agent_type_owner,
    chain_occurrences_mut, human_approval_middleware_parameters,
};
use super::*;
use golem_human_approval::{
    ApprovalDecision, ApprovalOwner, ApprovalRecord, ApprovalServiceConfig, ApprovalState,
    ApprovalStore,
};
use golem_test_framework::dsl::assert_pending_for;
use golem_test_framework::oplog::OplogView;
use test_r::test;
use tokio::sync::mpsc::error::TryRecvError;

/// The middleware under test.
const APPROVAL_MIDDLEWARE: &str = "human-approval";

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromiseCompletion {
    oplog_idx: u64,
    data: Vec<u8>,
}

struct ApprovalHarness {
    request_url: String,
    service_url: String,
    completions: tokio::sync::mpsc::UnboundedReceiver<PromiseCompletion>,
    client: reqwest::Client,
    _store_dir: tempfile::TempDir,
    service_task: tokio::task::JoinHandle<()>,
    callback_task: tokio::task::JoinHandle<()>,
}

impl ApprovalHarness {
    async fn start() -> Self {
        async fn complete(
            headers: axum::http::HeaderMap,
            State(completions): State<tokio::sync::mpsc::UnboundedSender<PromiseCompletion>>,
            axum::Json(completion): axum::Json<PromiseCompletion>,
        ) -> Result<axum::Json<bool>, axum::http::StatusCode> {
            if headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                != Some("Bearer golem-token")
            {
                return Err(axum::http::StatusCode::UNAUTHORIZED);
            }
            completions.send(completion).unwrap();
            Ok(axum::Json(true))
        }

        let callback_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let callback_port = callback_listener.local_addr().unwrap().port();
        let (completion_tx, completions) = tokio::sync::mpsc::unbounded_channel();
        let callback_task = tokio::spawn(async move {
            axum::serve(
                callback_listener,
                Router::new()
                    .route(
                        "/v1/runtime/envs/{env}/agents/{agent}/complete",
                        post(complete),
                    )
                    .with_state(completion_tx),
            )
            .await
            .unwrap();
        });

        let service_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service_port = service_listener.local_addr().unwrap().port();
        let store_dir = tempfile::tempdir().unwrap();
        let store = ApprovalStore::open(store_dir.path().join("approvals.json")).unwrap();
        let app = golem_human_approval::router(
            store,
            ApprovalServiceConfig {
                request_token: "request-token".to_string(),
                decision_token: "decision-token".to_string(),
                golem_api_url: format!("http://127.0.0.1:{callback_port}"),
                golem_api_token: "golem-token".to_string(),
            },
        );
        let service_task = tokio::spawn(async move {
            axum::serve(service_listener, app).await.unwrap();
        });
        Self {
            request_url: format!("http://127.0.0.1:{service_port}/v1/requests"),
            service_url: format!("http://127.0.0.1:{service_port}"),
            completions,
            client: reqwest::Client::new(),
            _store_dir: store_dir,
            service_task,
            callback_task,
        }
    }

    /// The approval records, once there are at least `expected`.
    async fn pending(&self, expected: usize) -> anyhow::Result<Vec<ApprovalRecord>> {
        within(
            SETTLE_TIMEOUT,
            "approval request",
            spin_until(SETTLE_TIMEOUT, "approval request", || async {
                let response = self
                    .client
                    .get(format!("{}/v1/requests", self.service_url))
                    .bearer_auth("decision-token")
                    .send()
                    .await?;
                let records = response
                    .error_for_status()?
                    .json::<Vec<ApprovalRecord>>()
                    .await?;
                if records.len() >= expected {
                    Ok(Ok(records))
                } else {
                    Ok(Err(format!("{} of {expected} requests", records.len())))
                }
            }),
        )
        .await?
    }

    async fn decide(
        &self,
        record: &ApprovalRecord,
        owner: ApprovalOwner,
        state: ApprovalState,
        token: &str,
    ) -> reqwest::Response {
        self.client
            .post(format!(
                "{}/v1/requests/{}/decision",
                self.service_url, record.request.request_id
            ))
            .bearer_auth(token)
            .json(&ApprovalDecision {
                owner,
                state,
                decided_by: "operator-7".to_string(),
            })
            .send()
            .await
            .unwrap()
    }

    async fn abandon(&self, record: &ApprovalRecord) -> reqwest::Response {
        self.client
            .post(format!(
                "{}/v1/requests/{}/abandon",
                self.service_url, record.request.request_id
            ))
            .bearer_auth("decision-token")
            .json(&record.request.owner)
            .send()
            .await
            .unwrap()
    }

    async fn completion(&mut self) -> anyhow::Result<PromiseCompletion> {
        within(SETTLE_TIMEOUT, "approval callback", self.completions.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("approval callback server stopped"))
    }
}

impl Drop for ApprovalHarness {
    fn drop(&mut self) {
        self.service_task.abort();
        self.callback_task.abort();
    }
}

/// The approval service, the probe chain of [`APPROVAL_MIDDLEWARE`] deployed with the service's
/// request URL and the `production-change` policy, the probe effect server, and the agent
/// environment that reaches both.
struct ApprovalChain {
    approval: ApprovalHarness,
    chain: ProbeChain,
    probe: ProbeEffectServer,
    env: HashMap<String, String>,
}

impl ApprovalChain {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let approval = ApprovalHarness::start().await;
        let mut chain = ProbeChain::start(
            deps,
            last_unique_id,
            provider,
            caller,
            TestExecutorOverrides::default(),
            &[APPROVAL_MIDDLEWARE],
        )
        .await?;
        chain_occurrences_mut(
            &mut chain.deployment,
            &agent_type_owner(CALLER_AGENT_TYPE),
            PROBE_TOOL,
        )[0]
        .parameters = human_approval_middleware_parameters(
            chain.middleware.definition(APPROVAL_MIDDLEWARE),
            &approval.request_url,
            "production-change",
        );
        chain.fixture.deploy(chain.deployment.clone());
        let probe = ProbeEffectServer::start().await?;
        let mut env = probe.env();
        env.insert(
            "GOLEM_HUMAN_APPROVAL_REQUEST_TOKEN".to_string(),
            "request-token".to_string(),
        );
        Ok(Self {
            approval,
            chain,
            probe,
            env,
        })
    }
}

/// Completes the promise of `worker_id` that the approval callback names, with its data.
async fn complete_approval(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    completion: PromiseCompletion,
) -> anyhow::Result<()> {
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor
                .promise_id(worker_id, OplogIndex::from_u64(completion.oplog_idx))
                .await?,
            completion.data,
        )
        .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn approval_pending_blocks_dispatch_survives_restart_and_approves_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ApprovalChain {
        mut approval,
        chain,
        mut probe,
        env,
    } = ApprovalChain::start(deps, last_unique_id, provider, caller).await?;
    let executor = &chain.fixture.executor;
    let caller_component = &chain.fixture.caller;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "human-approval-restart");
    let worker_id = executor
        .start_agent_with(&caller_component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let invocation = executor.invoke_and_await_agent(
        caller_component,
        &agent_id,
        "middleware_probe_once",
        data_value!("approval-restart"),
    );
    tokio::pin!(invocation);
    let requests = tokio::select! {
        requests = approval.pending(1) => requests?,
        result = invocation.as_mut() => anyhow::bail!("approval did not block dispatch: {result:?}"),
    };

    // A pending approval holds the call before dispatch.
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.state, ApprovalState::Pending);
    assert_eq!(request.request.policy, "production-change");
    assert_eq!(request.request.tool_name, PROBE_TOOL);
    assert!(
        ["anonymous", "user", "account", "agent", "tool"]
            .contains(&request.request.principal.as_str())
    );
    assert!(matches!(probe.effects.try_recv(), Err(TryRecvError::Empty)));

    // The pending approval survives a crash of the owner.
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    executor.simulated_crash(&worker_id).await?;
    assert_pending_for(
        &mut invocation.as_mut(),
        QUIET_WINDOW,
        "the invocation waits for the approval after the crash",
    )
    .await;
    assert_eq!(approval.pending(1).await?.len(), 1);

    // Approval dispatches the call once.
    assert!(
        approval
            .decide(
                request,
                request.request.owner.clone(),
                ApprovalState::Approved,
                "decision-token",
            )
            .await
            .status()
            .is_success()
    );
    let completion = approval.completion().await?;
    complete_approval(executor, &worker_id, completion).await?;
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(result, "leaf(approval-restart)");
    assert_eq!(
        probe.effects.recv().await.as_deref(),
        Some("approval-restart")
    );

    // A repeated approval neither calls back nor dispatches again.
    assert!(
        approval
            .decide(
                request,
                request.request.owner.clone(),
                ApprovalState::Approved,
                "decision-token",
            )
            .await
            .status()
            .is_success()
    );
    {
        let mut callback = std::pin::pin!(approval.completions.recv());
        assert_pending_for(
            &mut callback,
            QUIET_WINDOW,
            "a repeated approval must not call back",
        )
        .await;
    }
    assert!(matches!(probe.effects.try_recv(), Err(TryRecvError::Empty)));
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL)
            .len(),
        1
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn approval_decisions_are_authenticated_owner_bound_and_denial_never_dispatches(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ApprovalChain {
        mut approval,
        chain,
        mut probe,
        env,
    } = ApprovalChain::start(deps, last_unique_id, provider, caller).await?;
    let executor = &chain.fixture.executor;
    let caller_component = &chain.fixture.caller;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "human-approval-denied");
    let worker_id = executor
        .start_agent_with(&caller_component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let invocation = executor.invoke_and_await_agent(
        caller_component,
        &agent_id,
        "middleware_probe_once",
        data_value!("approval-denied"),
    );
    tokio::pin!(invocation);
    let requests = tokio::select! {
        requests = approval.pending(1) => requests?,
        result = invocation.as_mut() => anyhow::bail!("approval did not block dispatch: {result:?}"),
    };
    let request = &requests[0];

    // A decision needs the decision token and the request's owner.
    assert_eq!(
        approval
            .decide(
                request,
                request.request.owner.clone(),
                ApprovalState::Approved,
                "wrong-token",
            )
            .await
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    let mut wrong_owner = request.request.owner.clone();
    wrong_owner.agent_id = uuid::Uuid::from_u128(99);
    assert_eq!(
        approval
            .decide(
                request,
                wrong_owner,
                ApprovalState::Approved,
                "decision-token",
            )
            .await
            .status(),
        reqwest::StatusCode::CONFLICT
    );

    // Denial fails the call without dispatch.
    assert!(
        approval
            .decide(
                request,
                request.request.owner.clone(),
                ApprovalState::Denied,
                "decision-token",
            )
            .await
            .status()
            .is_success()
    );
    let completion = approval.completion().await?;
    complete_approval(executor, &worker_id, completion).await?;
    let error = invocation
        .await
        .expect_err("denial must fail the invocation");
    assert!(format!("{error:?}").contains("human approval was denied"));
    assert!(matches!(probe.effects.try_recv(), Err(TryRecvError::Empty)));

    // A denied request takes no later decision.
    assert_eq!(
        approval
            .decide(
                request,
                request.request.owner.clone(),
                ApprovalState::Approved,
                "decision-token",
            )
            .await
            .status(),
        reqwest::StatusCode::CONFLICT
    );
    Ok(())
}

/// Starts a detached call of the agent `human-approval-detached`, approves its request and
/// waits for its effect. Returns the ID of its request.
async fn approve_detached_call(setup: &mut ApprovalChain) -> anyhow::Result<uuid::Uuid> {
    let executor = &setup.chain.fixture.executor;
    let caller_component = &setup.chain.fixture.caller;
    let detached_id = agent_key!(CALLER_AGENT_TYPE, "human-approval-detached");
    let detached_worker = executor
        .start_agent_with(
            &caller_component.id,
            detached_id.clone(),
            setup.env.clone(),
            Vec::new(),
        )
        .await?;
    executor
        .invoke_agent(
            caller_component,
            &detached_id,
            "middleware_probe_once",
            data_value!("approval-detached"),
        )
        .await?;
    let requests = setup.approval.pending(1).await?;
    let detached = &requests[0];
    let detached_request_id = detached.request.request_id;
    assert!(
        setup
            .approval
            .decide(
                detached,
                detached.request.owner.clone(),
                ApprovalState::Approved,
                "decision-token",
            )
            .await
            .status()
            .is_success()
    );
    let completion = setup.approval.completion().await?;
    complete_approval(executor, &detached_worker, completion).await?;
    assert_eq!(
        setup.probe.effects.recv().await.as_deref(),
        Some("approval-detached")
    );
    Ok(detached_request_id)
}

/// Starts a call of the agent `human-approval-cancelled`, cancels its pending request and
/// checks that the call fails. Returns the ID of its request.
async fn cancel_pending_approval(
    setup: &mut ApprovalChain,
    detached_request_id: uuid::Uuid,
) -> anyhow::Result<uuid::Uuid> {
    let executor = &setup.chain.fixture.executor;
    let caller_component = &setup.chain.fixture.caller;
    let cancelled_id = agent_key!(CALLER_AGENT_TYPE, "human-approval-cancelled");
    let cancelled_worker = executor
        .start_agent_with(
            &caller_component.id,
            cancelled_id.clone(),
            setup.env.clone(),
            Vec::new(),
        )
        .await?;
    let cancelled_invocation = executor.invoke_and_await_agent(
        caller_component,
        &cancelled_id,
        "middleware_probe_once",
        data_value!("approval-cancelled"),
    );
    tokio::pin!(cancelled_invocation);
    let requests = tokio::select! {
        requests = setup.approval.pending(2) => requests?,
        result = cancelled_invocation.as_mut() => anyhow::bail!("cancellation request did not remain pending: {result:?}"),
    };
    let cancelled = requests
        .iter()
        .find(|record| record.request.request_id != detached_request_id)
        .unwrap();
    let cancelled_request_id = cancelled.request.request_id;
    assert!(
        setup
            .approval
            .decide(
                cancelled,
                cancelled.request.owner.clone(),
                ApprovalState::Cancelled,
                "decision-token",
            )
            .await
            .status()
            .is_success()
    );
    let completion = setup.approval.completion().await?;
    complete_approval(executor, &cancelled_worker, completion).await?;
    assert!(cancelled_invocation.await.is_err());
    Ok(cancelled_request_id)
}

/// Starts a call of the agent `human-approval-terminated`, deletes the agent while its request
/// is pending, abandons the request and checks that it takes no later approval.
async fn terminate_owner_with_pending_approval(
    setup: &mut ApprovalChain,
    detached_request_id: uuid::Uuid,
    cancelled_request_id: uuid::Uuid,
) -> anyhow::Result<()> {
    let executor = &setup.chain.fixture.executor;
    let caller_component = &setup.chain.fixture.caller;
    let terminated_id = agent_key!(CALLER_AGENT_TYPE, "human-approval-terminated");
    let terminated_worker = executor
        .start_agent_with(
            &caller_component.id,
            terminated_id.clone(),
            setup.env.clone(),
            Vec::new(),
        )
        .await?;
    let terminated_invocation = executor.invoke_and_await_agent(
        caller_component,
        &terminated_id,
        "middleware_probe_once",
        data_value!("approval-terminated"),
    );
    tokio::pin!(terminated_invocation);
    let requests = tokio::select! {
        requests = setup.approval.pending(3) => requests?,
        result = terminated_invocation.as_mut() => anyhow::bail!("termination request did not remain pending: {result:?}"),
    };
    let terminated = requests
        .iter()
        .find(|record| {
            record.request.request_id != detached_request_id
                && record.request.request_id != cancelled_request_id
        })
        .unwrap();
    executor.delete_worker(&terminated_worker).await?;
    assert!(terminated_invocation.await.is_err());
    assert!(
        setup
            .approval
            .abandon(terminated)
            .await
            .status()
            .is_success()
    );
    assert_eq!(
        setup
            .approval
            .decide(
                terminated,
                terminated.request.owner.clone(),
                ApprovalState::Approved,
                "decision-token",
            )
            .await
            .status(),
        reqwest::StatusCode::CONFLICT
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn approval_detach_cancel_and_owner_termination_have_distinct_terminals(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut setup = ApprovalChain::start(deps, last_unique_id, provider, caller).await?;

    let detached_request_id = approve_detached_call(&mut setup).await?;
    let cancelled_request_id = cancel_pending_approval(&mut setup, detached_request_id).await?;
    terminate_owner_with_pending_approval(&mut setup, detached_request_id, cancelled_request_id)
        .await?;

    // Only the approved detached call dispatched.
    assert!(matches!(
        setup.probe.effects.try_recv(),
        Err(TryRecvError::Empty)
    ));
    Ok(())
}
