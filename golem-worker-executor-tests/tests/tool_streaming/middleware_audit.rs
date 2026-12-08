// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

//! The shipped audit middleware commits one payload-free record per logical call and
//! occurrence, and its sink delivery stays replay-stable across a crash after the commit.

use super::support::{
    CALLER_AGENT_TYPE, PROBE_TOOL, SecretPolicyEvidence, StreamEvidence, agent_type_owner,
    audit_middleware_parameters, chain_occurrences_mut, environment_string_secret,
    extracted_metadata, install_middleware_chain, oidc_principal, rust_provider_deployment,
};
use super::*;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::tool_middleware::CompiledToolMiddlewareOccurrence;
use golem_test_framework::dsl::AgentResult;
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::Teardown;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use test_r::test;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// The WASM file name of the shipped audit middleware.
const AUDIT_MIDDLEWARE_WASM: &str = "golem_audit_middleware_release";
/// The agent type of the Rust caller whose tool calls carry a secret handle.
const SECRET_CALLER_AGENT_TYPE: &str = "ToolSecretCaller";
/// The tool whose input carries a secret handle.
const SECRET_POLICY_TOOL: &str = "secret-policy-probe";
/// The streaming tool of the Rust provider.
const STREAMING_TOOL: &str = "streaming";

/// The path of an audit sink and the failure texts of its checks.
struct AuditSinkRoute {
    path: &'static str,
    missing_key: &'static str,
    non_ascii_key: &'static str,
}

/// The sink of the shipped-audit tests.
const RECORDS_SINK: AuditSinkRoute = AuditSinkRoute {
    path: "/records",
    missing_key: "audit request idempotency key",
    non_ascii_key: "ASCII audit idempotency key",
};

/// The sink of the deployed audit contract tests.
const GOL40_K1_SINK: AuditSinkRoute = AuditSinkRoute {
    path: "/gol40-k1-records",
    missing_key: "AUDIT-1 requires an idempotency-key header",
    non_ascii_key: "audit idempotency keys are ASCII",
};

#[derive(Clone)]
struct AuditSinkState {
    route: &'static AuditSinkRoute,
    attempts: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    committed: Arc<Mutex<BTreeMap<String, serde_json::Value>>>,
    block_first_after_commit: Arc<AtomicBool>,
    committed_while_blocked: Arc<Notify>,
}

/// An audit sink. It records every delivery attempt with its idempotency key, and commits the
/// first record of each key. When it blocks the first commit, it notifies
/// `committed_while_blocked` after the commit and never answers that request. Dropping it stops
/// the server.
struct AuditSink {
    url: String,
    attempts: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    committed: Arc<Mutex<BTreeMap<String, serde_json::Value>>>,
    committed_while_blocked: Arc<Notify>,
    _server: LocalHttpServer,
}

impl AuditSink {
    async fn start(
        route: &'static AuditSinkRoute,
        block_first_after_commit: bool,
    ) -> anyhow::Result<Self> {
        async fn commit(
            State(state): State<AuditSinkState>,
            headers: axum::http::HeaderMap,
            axum::Json(record): axum::Json<serde_json::Value>,
        ) -> axum::http::StatusCode {
            let key = headers
                .get("idempotency-key")
                .expect(state.route.missing_key)
                .to_str()
                .expect(state.route.non_ascii_key)
                .to_string();
            assert_eq!(
                record["policyInvocationKey"], key,
                "the body and transport carry one durable record identity"
            );
            state
                .attempts
                .lock()
                .unwrap()
                .push((key.clone(), record.clone()));
            state.committed.lock().unwrap().entry(key).or_insert(record);
            if state.block_first_after_commit.swap(false, Ordering::SeqCst) {
                state.committed_while_blocked.notify_one();
                std::future::pending::<()>().await;
            }
            axum::http::StatusCode::NO_CONTENT
        }

        let state = AuditSinkState {
            route,
            attempts: Default::default(),
            committed: Default::default(),
            block_first_after_commit: Arc::new(AtomicBool::new(block_first_after_commit)),
            committed_while_blocked: Default::default(),
        };
        let server = LocalHttpServer::serve(
            Router::new()
                .route(route.path, post(commit))
                .with_state(state.clone()),
        )
        .await?;
        Ok(Self {
            url: server.url(route.path),
            attempts: state.attempts,
            committed: state.committed,
            committed_while_blocked: state.committed_while_blocked,
            _server: server,
        })
    }
}

/// An executor over a fresh environment state service, the stored provider, caller and shipped
/// audit middleware, and the provider deployment bound to `agent_type` with an audit chain of
/// `tool`. It deploys nothing until [`AuditChain::deploy`].
struct AuditChain {
    context: TestContext,
    environment: Arc<TestEnvironmentStateService>,
    executor: TestWorkerExecutor,
    caller: ComponentDto,
    deployment: ToolDeploymentState,
    definition: ToolMiddleware,
    agent_type: String,
    tool: String,
}

impl AuditChain {
    /// Starts the executor, with the `tool_secret` environment secret of `secret_before_start`
    /// already set, stores provider, caller and audit middleware in this order, and installs one
    /// audit occurrence per `(label, sink_url)` of `occurrences`, outermost first.
    #[allow(clippy::too_many_arguments)]
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        audit: &PrecompiledComponent,
        agent_type: &str,
        tool: &str,
        secret_before_start: Option<&str>,
        occurrences: &[(&str, &str)],
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let environment = Arc::new(TestEnvironmentStateService::default());
        if let Some(plaintext) = secret_before_start {
            environment.set_agent_secret(environment_string_secret(
                context.default_environment_id,
                "tool_secret",
                plaintext,
            ));
        }
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides::default().with_environment_state(&environment),
        )
        .await?;
        let provider_component = executor
            .component_dep(&context.default_environment_id, provider)
            .store()
            .await?;
        let caller_component = executor
            .component_dep(&context.default_environment_id, caller)
            .store()
            .await?;
        let audit_component = executor
            .component_dep(&context.default_environment_id, audit)
            .store()
            .await?;
        let provider_metadata = extracted_metadata(deps, &provider.wasm_name).await?;
        let audit_metadata = extracted_metadata(deps, AUDIT_MIDDLEWARE_WASM).await?;
        let definition = audit_metadata
            .tool_middlewares
            .iter()
            .find(|definition| definition.name == "audit")
            .expect("shipped audit middleware metadata")
            .clone();
        let agent_type_name = AgentTypeName(agent_type.to_string());
        let tool_name = ToolName::try_from(tool).unwrap();
        let mut deployment = rust_provider_deployment(
            context.account_id,
            &provider_component,
            provider_metadata.tools,
        )
        .bound_to(agent_type)
        .build();
        install_middleware_chain(
            &mut deployment,
            &agent_type_name,
            &tool_name,
            &audit_component,
            &audit_metadata.tool_middlewares,
            occurrences
                .iter()
                .map(|(label, sink_url)| {
                    (
                        definition.name.as_str(),
                        audit_middleware_parameters(&definition, label, sink_url),
                    )
                })
                .collect(),
        );
        Ok(Self {
            context,
            environment,
            executor,
            caller: caller_component,
            deployment,
            definition,
            agent_type: agent_type.to_string(),
            tool: tool.to_string(),
        })
    }

    /// The audit occurrences of the chain, outermost first.
    fn occurrences_mut(&mut self) -> &mut Vec<CompiledToolMiddlewareOccurrence> {
        chain_occurrences_mut(
            &mut self.deployment,
            &agent_type_owner(&self.agent_type),
            &self.tool,
        )
    }

    /// Makes the current deployment the tool deployment of the caller component.
    fn deploy(&self) {
        self.environment.set_tool_deployment(
            self.context.default_environment_id,
            self.caller.id,
            self.caller.revision,
            Some(self.deployment.clone()),
        );
    }
}

/// Spawns `middleware_probe_once("logical-call")` of `agent_id` with `key`.
fn spawn_keyed_probe(
    executor: &TestWorkerExecutor,
    caller: &ComponentDto,
    agent_id: &ParsedAgentKey,
    key: &IdempotencyKey,
) -> JoinHandle<anyhow::Result<AgentResult>> {
    let executor = executor.clone();
    let caller = caller.clone();
    let agent_id = agent_id.clone();
    let key = key.clone();
    tokio::spawn(async move {
        executor
            .invoke_and_await_agent_with_key(
                &caller,
                &agent_id,
                &key,
                "middleware_probe_once",
                data_value!("logical-call"),
            )
            .await
    })
}

/// Calls `middleware_probe_once("logical-call")` of `agent_id` with `key`.
async fn keyed_probe(
    executor: &TestWorkerExecutor,
    caller: &ComponentDto,
    agent_id: &ParsedAgentKey,
    key: &IdempotencyKey,
) -> anyhow::Result<String> {
    executor
        .invoke_and_await_agent_with_key(
            caller,
            agent_id,
            key,
            "middleware_probe_once",
            data_value!("logical-call"),
        )
        .await?
        .into_typed()
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn shipped_audit_records_payload_free_success_error_and_stream_summaries(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("audit_middleware")] audit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let sink = AuditSink::start(&RECORDS_SINK, false).await?;
    let chain = AuditChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        audit,
        CALLER_AGENT_TYPE,
        STREAMING_TOOL,
        None,
        &[("summary-contract", sink.url.as_str())],
    )
    .await?;
    chain.deploy();

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "shipped-audit-summaries");
    let sensitive_input = b"stream-payload-must-not-be-recorded".to_vec();
    let success: StreamEvidence = chain
        .executor
        .invoke_and_await_agent(
            &chain.caller,
            &agent_id,
            "collect",
            data_value!("echo", sensitive_input.clone(), 7_u32),
        )
        .await?
        .into_typed()?;
    assert_eq!(success.output, sensitive_input);
    assert_eq!(success.completion, "ok");
    let error: StreamEvidence = chain
        .executor
        .invoke_and_await_agent(
            &chain.caller,
            &agent_id,
            "result_before_stdout",
            data_value!("declared-error"),
        )
        .await?
        .into_typed()?;
    assert_eq!(error.output, b"marker:");
    assert!(error.completion.contains("Declared"));

    let committed = sink.committed.lock().unwrap();
    assert_eq!(committed.len(), 2);
    let success_record = committed
        .values()
        .find(|record| record["outcome"]["kind"] == "success")
        .expect("success audit record");
    assert_eq!(success_record["toolName"], STREAMING_TOOL);
    assert_eq!(success_record["stdout"]["declared"], true);
    assert_eq!(success_record["stdout"]["bytes"], sensitive_input.len());
    assert_eq!(success_record["stdout"]["terminal"], "finished");
    assert_eq!(success_record["stderr"]["declared"], false);
    let error_record = committed
        .values()
        .find(|record| record["outcome"]["kind"] == "error")
        .expect("error audit record");
    assert_eq!(error_record["outcome"]["errorKind"], "tool");
    assert!(error_record["outcome"]["customName"].is_string());
    assert_eq!(error_record["stdout"]["declared"], true);
    assert_eq!(error_record["stdout"]["bytes"], 7);

    // The records carry no payload.
    let records = serde_json::to_string(&*committed)?;
    assert!(!records.contains("stream-payload-must-not-be-recorded"));
    assert!(!records.contains("bytes_read"));
    drop(committed);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn shipped_audit_duplicate_occurrences_pass_opaque_secret_and_record_safe_attribution(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("audit_middleware")] audit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let sink = AuditSink::start(&RECORDS_SINK, false).await?;
    let plaintext = "audit-must-never-record-this-plaintext";
    let mut chain = AuditChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        audit,
        SECRET_CALLER_AGENT_TYPE,
        SECRET_POLICY_TOOL,
        Some(plaintext),
        &[
            ("security", sink.url.as_str()),
            ("operations", sink.url.as_str()),
        ],
    )
    .await?;
    let occurrences = chain.occurrences_mut();
    for occurrence in occurrences.iter_mut() {
        occurrence.secret_keys_readable = SecretKeyScope::Keys(Default::default());
        occurrence.secret_keys_revealable = SecretKeyScope::Keys(Default::default());
    }
    assert!(occurrences.iter().all(|occurrence| {
        occurrence.secret_keys_readable == SecretKeyScope::Keys(Default::default())
            && occurrence.secret_keys_revealable == SecretKeyScope::Keys(Default::default())
    }));
    chain.deploy();

    let agent_id = agent_key!(SECRET_CALLER_AGENT_TYPE, "shipped-audit-secret");
    let owner_agent_id = crate::agent::keyed_agent_id(chain.caller.environment_id, &agent_id)
        .agent_id
        .to_string();
    let evidence = chain
        .executor
        .invoke_and_await_agent_as_caller(
            &chain.caller,
            &agent_id,
            oidc_principal("audit-user"),
            "inspect_secret_policy",
            data_value!(),
        )
        .await?
        .into_typed::<SecretPolicyEvidence>()?;
    assert!(
        evidence.leaf_revealed,
        "leaf independently consumes the secret"
    );
    assert!(
        evidence.middleware.is_empty(),
        "audit does not alter the result"
    );

    let committed = sink.committed.lock().unwrap();
    assert_eq!(committed.len(), 2, "each duplicate occurrence commits once");
    let mut labels = committed
        .values()
        .map(|record| record["occurrenceLabel"].as_str().unwrap())
        .collect::<Vec<_>>();
    labels.sort_unstable();
    assert_eq!(labels, ["operations", "security"]);
    for (key, record) in committed.iter() {
        assert_eq!(record["version"], 1);
        assert_eq!(record["policyInvocationKey"], key.as_str());
        assert_eq!(record["toolName"], SECRET_POLICY_TOOL);
        assert_eq!(record["input"]["secretHandles"], 1);
        assert_eq!(record["outcome"]["kind"], "success");
        // The middleware reads the immediate caller from the invocation context: the agent
        // whose call reached the tool, which the user invoked.
        assert_eq!(record["principal"]["kind"], "agent");
        assert!(
            record["principal"]["subject"]
                .as_str()
                .is_some_and(|subject| subject.starts_with("agent:")),
            "{record}"
        );
        assert!(record["owner"]["agentId"].as_str() == Some(owner_agent_id.as_str()));
        assert!(!record.to_string().contains(plaintext));
    }
    let keys = committed.keys().collect::<Vec<_>>();
    assert_ne!(keys[0], keys[1], "occurrences have distinct logical keys");
    drop(committed);
    assert_eq!(sink.attempts.lock().unwrap().len(), 2);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn shipped_audit_sink_deduplicates_crash_after_commit_and_keeps_pinned_policy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("audit_middleware")] audit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let sink = AuditSink::start(&RECORDS_SINK, true).await?;
    let mut chain = AuditChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        audit,
        CALLER_AGENT_TYPE,
        PROBE_TOOL,
        None,
        &[("pinned-before-crash", sink.url.as_str())],
    )
    .await?;
    chain.deploy();
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "audit-crash-window");
    let worker_id = chain
        .executor
        .start_agent(&chain.caller.id, agent_id.clone())
        .await?;
    let invocation_key = IdempotencyKey::fresh();
    let invocation = spawn_keyed_probe(&chain.executor, &chain.caller, &agent_id, &invocation_key);
    sink.committed_while_blocked.notified().await;
    assert_eq!(sink.attempts.lock().unwrap().len(), 1);
    assert_eq!(sink.committed.lock().unwrap().len(), 1);

    // The executor dies after the sink commit, with a changed policy deployed.
    chain.occurrences_mut()[0].parameters =
        audit_middleware_parameters(&chain.definition, "changed-after-crash", &sink.url);
    chain.deploy();
    invocation.abort();
    let _ = invocation.await;
    chain.executor = chain.executor.restart(Teardown::Shutdown).await?;

    let result = keyed_probe(&chain.executor, &chain.caller, &agent_id, &invocation_key).await?;
    assert_eq!(result, "leaf(logical-call)");

    // The retry carries the same key and the admitted policy; the sink commits once.
    {
        let attempts = sink.attempts.lock().unwrap();
        assert_eq!(
            attempts.len(),
            2,
            "delivery attempt repeats after the crash"
        );
        assert_eq!(attempts[0].0, attempts[1].0, "logical key is replay-stable");
        assert_eq!(
            attempts[1].1["occurrenceLabel"], "pinned-before-crash",
            "reconstruction uses the admitted policy occurrence"
        );
    }
    assert_eq!(
        sink.committed.lock().unwrap().len(),
        1,
        "sink commits one logical record"
    );

    // A completed replay does not deliver again.
    let duplicate = keyed_probe(&chain.executor, &chain.caller, &agent_id, &invocation_key).await?;
    assert_eq!(duplicate, "leaf(logical-call)");
    assert_eq!(
        sink.attempts.lock().unwrap().len(),
        2,
        "completed replay does not contact the sink"
    );
    let oplog = chain
        .executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        oplog
            .entity_starts(PublicAgentEntityKind::ToolMiddleware, "audit")
            .len(),
        1,
        "one logical audit entity invocation"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn audit_1_deployed_records_exact_success_error_stream_and_owner_summaries_after_sink_commit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("audit_middleware")] audit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let sink = AuditSink::start(&GOL40_K1_SINK, false).await?;
    let chain = AuditChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        audit,
        CALLER_AGENT_TYPE,
        STREAMING_TOOL,
        None,
        &[("summary-contract", sink.url.as_str())],
    )
    .await?;
    chain.deploy();
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "gol40-k1-audit-summary");
    let sensitive_input = b"gol40-k1-stream-payload-must-not-be-recorded".to_vec();
    let success: StreamEvidence = chain
        .executor
        .invoke_and_await_agent(
            &chain.caller,
            &agent_id,
            "collect",
            data_value!("echo", sensitive_input.clone(), 7_u32),
        )
        .await?
        .into_typed()?;
    assert_eq!(success.output, sensitive_input);
    let error: StreamEvidence = chain
        .executor
        .invoke_and_await_agent(
            &chain.caller,
            &agent_id,
            "result_before_stdout",
            data_value!("declared-error"),
        )
        .await?
        .into_typed()?;
    assert!(error.completion.contains("Declared"));

    let committed = sink.committed.lock().unwrap();
    assert_eq!(committed.len(), 2, "one committed record per logical call");
    let success_record = committed
        .values()
        .find(|record| record["outcome"]["kind"] == "success")
        .expect("success audit record");
    assert_eq!(success_record["version"], 1);
    assert_eq!(success_record["occurrenceLabel"], "summary-contract");
    assert_eq!(success_record["toolName"], STREAMING_TOOL);
    assert_eq!(success_record["commandPath"], serde_json::json!(["run"]));
    // The middleware sees the calling agent as the immediate caller.
    assert_eq!(success_record["principal"]["kind"], "agent");
    assert_eq!(
        success_record["owner"]["agentId"],
        crate::agent::keyed_agent_id(chain.caller.environment_id, &agent_id)
            .agent_id
            .to_string()
    );
    assert_eq!(success_record["stdout"]["declared"], true);
    assert_eq!(success_record["stdout"]["chunks"], 7);
    assert_eq!(success_record["stdout"]["bytes"], sensitive_input.len());
    assert_eq!(success_record["stdout"]["terminal"], "finished");
    assert_eq!(success_record["stderr"]["declared"], false);
    let error_record = committed
        .values()
        .find(|record| record["outcome"]["kind"] == "error")
        .expect("error audit record");
    assert_eq!(
        error_record["outcome"]["errorKind"], "tool",
        "unexpected error record: {error_record}"
    );
    assert!(error_record["outcome"]["customName"].is_string());
    assert_eq!(error_record["stdout"]["bytes"], 7);
    for (key, record) in committed.iter() {
        assert_eq!(record["policyInvocationKey"], key.as_str());
    }

    // The records carry no payload.
    let encoded = serde_json::to_string(&*committed)?;
    assert!(!encoded.contains("gol40-k1-stream-payload-must-not-be-recorded"));
    assert!(!encoded.contains("declared-error"));
    drop(committed);
    assert_eq!(sink.attempts.lock().unwrap().len(), 2);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn audit_2_deployed_duplicate_occurrences_use_distinct_keys_and_pass_opaque_secret_without_reveal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("audit_middleware")] audit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let sink = AuditSink::start(&GOL40_K1_SINK, false).await?;
    let mut chain = AuditChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        audit,
        SECRET_CALLER_AGENT_TYPE,
        SECRET_POLICY_TOOL,
        None,
        &[
            ("security", sink.url.as_str()),
            ("operations", sink.url.as_str()),
        ],
    )
    .await?;
    chain.deploy();
    let plaintext = "gol40-k1-audit-must-never-record-this-plaintext";
    chain
        .environment
        .set_agent_secret(environment_string_secret(
            chain.context.default_environment_id,
            "tool_secret",
            plaintext,
        ));
    for occurrence in chain.occurrences_mut().iter_mut() {
        occurrence.secret_keys_readable = SecretKeyScope::Keys(Default::default());
        occurrence.secret_keys_revealable = SecretKeyScope::Keys(Default::default());
    }
    chain.deploy();

    let agent_id = agent_key!(SECRET_CALLER_AGENT_TYPE, "gol40-k1-audit-secret");
    let evidence = chain
        .executor
        .invoke_and_await_agent(
            &chain.caller,
            &agent_id,
            "inspect_secret_policy",
            data_value!(),
        )
        .await?
        .into_typed::<SecretPolicyEvidence>()?;
    assert!(
        evidence.leaf_revealed,
        "the leaf independently consumes the secret"
    );
    assert!(
        evidence.middleware.is_empty(),
        "audit preserves the leaf result"
    );

    let committed = sink.committed.lock().unwrap();
    assert_eq!(
        committed.len(),
        2,
        "each configured occurrence commits once"
    );
    let mut labels = committed
        .values()
        .map(|record| record["occurrenceLabel"].as_str().unwrap())
        .collect::<Vec<_>>();
    labels.sort_unstable();
    assert_eq!(labels, ["operations", "security"]);
    let keys = committed.keys().collect::<Vec<_>>();
    assert_ne!(
        keys[0], keys[1],
        "duplicate occurrences have distinct identities"
    );
    for (key, record) in committed.iter() {
        assert_eq!(record["policyInvocationKey"], key.as_str());
        assert_eq!(record["toolName"], SECRET_POLICY_TOOL);
        assert_eq!(record["input"]["secretHandles"], 1);
        assert_eq!(record["outcome"]["kind"], "success");
        assert_eq!(record["principal"]["kind"], "agent");
        assert!(!record.to_string().contains(plaintext));
        assert!(!record.to_string().contains("tool_secret"));
    }
    drop(committed);
    assert_eq!(sink.attempts.lock().unwrap().len(), 2);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn audit_3_crash_after_sink_commit_retries_same_key_deduplicates_and_replays_pinned_policy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("audit_middleware")] audit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let sink = AuditSink::start(&GOL40_K1_SINK, true).await?;
    let mut chain = AuditChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        audit,
        CALLER_AGENT_TYPE,
        PROBE_TOOL,
        None,
        &[("pinned-before-crash", sink.url.as_str())],
    )
    .await?;
    chain.deploy();
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "gol40-k1-audit-crash");
    let worker_id = chain
        .executor
        .start_agent(&chain.caller.id, agent_id.clone())
        .await?;
    let invocation_key = IdempotencyKey::fresh();
    let invocation = spawn_keyed_probe(&chain.executor, &chain.caller, &agent_id, &invocation_key);
    sink.committed_while_blocked.notified().await;
    assert_eq!(sink.attempts.lock().unwrap().len(), 1);
    assert_eq!(sink.committed.lock().unwrap().len(), 1);

    // The executor dies after the sink commit, with a changed policy deployed.
    chain.occurrences_mut()[0].parameters =
        audit_middleware_parameters(&chain.definition, "changed-after-crash", &sink.url);
    chain.deploy();
    invocation.abort();
    let _ = invocation.await;
    chain.executor = chain.executor.restart(Teardown::Shutdown).await?;

    let result = keyed_probe(&chain.executor, &chain.caller, &agent_id, &invocation_key).await?;
    assert_eq!(result, "leaf(logical-call)");

    // The retry carries the same record and the admitted policy; the sink commits once.
    {
        let attempts = sink.attempts.lock().unwrap();
        assert_eq!(
            attempts.len(),
            2,
            "delivery retries after the ambiguous crash"
        );
        assert_eq!(
            attempts[0].0, attempts[1].0,
            "replay preserves record identity"
        );
        assert_eq!(
            attempts[0].1, attempts[1].1,
            "replay preserves record contents"
        );
        assert_eq!(attempts[1].1["occurrenceLabel"], "pinned-before-crash");
    }
    assert_eq!(
        sink.committed.lock().unwrap().len(),
        1,
        "the endpoint-scoped (sink URL, policy key) identity commits once"
    );

    // A completed replay does not deliver again.
    let duplicate = keyed_probe(&chain.executor, &chain.caller, &agent_id, &invocation_key).await?;
    assert_eq!(duplicate, "leaf(logical-call)");
    assert_eq!(
        sink.attempts.lock().unwrap().len(),
        2,
        "completed replay does not contact the sink"
    );
    let oplog = chain
        .executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?;
    let audit_starts = oplog.entity_starts(PublicAgentEntityKind::ToolMiddleware, "audit");
    assert_eq!(audit_starts.len(), 1, "one logical audit entity invocation");
    Ok(())
}
