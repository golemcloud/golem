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

//! Native external tool admission and secrets, accepted tool output across cancellation and
//! executor loss, and the tool calls of a method after its return.

use super::support::{
    ENTITY_INVOKE_FN, RESTART_CALL_TIMEOUT, RustProviderFixture, TOOL_OUTPUT_FAIL_FN,
    TOOL_OUTPUT_WRITE_FN, after_return_finished, after_return_settled, after_return_tool_starts,
    assert_cooperatively_cancelled_tool_body, bool_input, expect_string_tool_result,
    extracted_metadata, invoke_no_stream, is_start_of, set_filesystem_access,
    set_tool_filesystem_access, string_input,
};
use super::*;
use golem_common::model::AgentInvocationOutput;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretRevision, CanonicalAgentSecretPath,
};
use golem_common::model::card::parse_polymorphic_permission;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::attachment::{
    ByteStreamCloseCause, ByteStreamFailure, ToolAttachmentTerminal,
};
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::public_egress::PublicSecretHoldAdmission;
use golem_common::model::oplog::payload::tool_attachment::ToolAttachmentTerminalOutcome;
use golem_common::model::oplog::{
    AgentError, HostRequestToolAttachmentFail, HostRequestToolAttachmentWrite,
    HostResponseToolAttachmentTerminalResult,
};
use golem_common::schema::SecretValuePayload;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_test_framework::dsl::poll_until;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::{
    ReplayAdmissionGateHandle, Teardown, agent_oplog_length, assert_worker_error,
};
use test_r::{test, timeout};

/// The host function that admits a tool response that holds a secret.
const SECRET_HOLD_ADMISSION_FN: &str = "golem::tool::internal::response-secret-hold-admission";

/// How long the read-only cache of `read_owner_file` may take to warm.
const CACHE_WARM_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the test waits between two calls of `read_owner_file` while the cache warms.
const CACHE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How long the after-return test waits between two oplog reads while the background tool
/// calls settle.
const SETTLED_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn native_external_tool_scalar_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let NativeOrderHttpServer {
        port: native_order_port,
        server: _native_order_server,
        effects: native_order_requests,
    } = start_native_order_http_server(None).await;
    let mut fixture =
        RustProviderFixture::start(deps, last_unique_id, provider, caller, Default::default())
            .await?;
    let mut deployment = fixture.provider_deployment();
    set_tool_filesystem_access(&mut deployment, "streaming", ToolFilesystemAccess::Allowed);
    fixture.deploy(deployment.clone());
    let caller_component = fixture.caller.clone();
    let executor = &fixture.executor;

    let agent_id = agent_key!("ToolStreamingCaller", "native-external-tool");
    let env = HashMap::from([(
        "NATIVE_ORDER_HTTP_PORT".to_string(),
        native_order_port.to_string(),
    )]);
    let worker_id = executor
        .start_agent_with(&caller_component.id, agent_id.clone(), env, Vec::new())
        .await?;
    executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "record_native_order",
            data_value!("A"),
        )
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let caller = callers::account(fixture.context.account_id);
    let key = IdempotencyKey::fresh();
    let input = filesystem_tool_input(vec![string_input("value", "native-order")]);

    let missing_id = crate::agent::keyed_agent_id(
        caller_component.environment_id,
        &agent_key!("ToolStreamingCaller", "missing-native-owner"),
    );
    invoke_no_stream(
        executor,
        &missing_id.agent_id,
        AgentFingerprint(uuid::Uuid::new_v4()),
        IdempotencyKey::fresh(),
        input.clone(),
        caller.clone(),
    )
    .await
    .expect_err("native admission must not create a missing owner");
    assert!(
        executor.get_worker_metadata(&missing_id).await.is_err(),
        "failed native admission created a durable owner"
    );

    let wrong_fingerprint = AgentFingerprint(uuid::Uuid::new_v4());
    let error = invoke_no_stream(
        executor,
        &worker_id.agent_id,
        wrong_fingerprint,
        IdempotencyKey::fresh(),
        input.clone(),
        caller.clone(),
    )
    .await
    .expect_err("wrong owner fingerprint must be rejected");
    assert!(
        matches!(
            &error,
            WorkerExecutorError::InvalidRequest { details }
                if details.contains("fingerprint does not match")
        ),
        "a wrong owner fingerprint must be rejected as an invalid request: {error}"
    );

    let output = invoke_no_stream(
        executor,
        &worker_id.agent_id,
        fingerprint,
        key.clone(),
        input.clone(),
        caller.clone(),
    )
    .await?;
    assert_eq!(
        expect_string_tool_result(output, "successful scalar")?,
        "no-stream:native-order"
    );
    assert_eq!(native_order_requests.load(Ordering::SeqCst), 1);

    executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "record_native_order",
            data_value!("B"),
        )
        .await?;
    let order: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/native-tool-order.log"),
        )
        .await?
        .into_typed()?;
    assert_eq!(order, "ATB");

    fixture.undeploy();
    let cached = invoke_no_stream(
        executor,
        &worker_id.agent_id,
        fingerprint,
        key.clone(),
        input.clone(),
        caller.clone(),
    )
    .await?;
    assert_eq!(
        expect_string_tool_result(cached, "cached scalar")?,
        "no-stream:native-order"
    );
    assert_eq!(
        native_order_requests.load(Ordering::SeqCst),
        1,
        "completed replay must not repeat the external HTTP effect"
    );

    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    let executor = &fixture.executor;

    // This is intentionally the first ingress after restart: native admission must cold-load an
    // existing owner, and the completed tool effect must replay rather than execute a second time.
    let restarted = invoke_no_stream(
        executor,
        &worker_id.agent_id,
        fingerprint,
        key,
        input.clone(),
        caller,
    )
    .await?;
    assert_eq!(
        expect_string_tool_result(restarted, "restarted scalar")?,
        "no-stream:native-order"
    );
    assert_eq!(
        native_order_requests.load(Ordering::SeqCst),
        1,
        "completed replay after executor restart must not repeat the external HTTP effect"
    );

    let reconstructed_order: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/native-tool-order.log"),
        )
        .await?
        .into_typed()?;
    assert_eq!(reconstructed_order, "ATB");
    assert_eq!(
        reconstructed_order.matches('T').count(),
        1,
        "completed replay must not duplicate the tool side effect"
    );
    assert_eq!(
        native_order_requests.load(Ordering::SeqCst),
        1,
        "owner reconstruction with the deployment removed must replay the recorded HTTP result instead of running the effect live"
    );

    // Warm the read-only cache: once populated, a cache hit adds no invocation entries.
    poll_until(
        CACHE_WARM_TIMEOUT,
        CACHE_POLL_INTERVAL,
        "read_owner_file to become cacheable",
        || async {
            let before = executor.oplog_max_index(&worker_id).await?;
            let _: String = executor
                .invoke_and_await_agent(
                    &caller_component,
                    &agent_id,
                    "read_owner_file",
                    data_value!("/native-tool-order.log"),
                )
                .await?
                .into_typed()?;
            let after = executor.oplog_max_index(&worker_id).await?;
            Ok(if after == before {
                Ok(())
            } else {
                Err(format!("the call grew the oplog from {before} to {after}"))
            })
        },
    )
    .await?;

    let error_input = filesystem_tool_input(vec![string_input("value", "native-error")]);
    fixture.deploy(deployment);
    let failed_mutation = invoke_no_stream(
        executor,
        &worker_id.agent_id,
        fingerprint,
        IdempotencyKey::fresh(),
        error_input,
        callers::account(fixture.context.account_id),
    )
    .await?;
    assert!(matches!(
        failed_mutation.result,
        AgentInvocationResult::ExternalTool { result: Err(_) }
    ));

    let before_read = executor.oplog_max_index(&worker_id).await?;
    let final_order: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/native-tool-order.log"),
        )
        .await?
        .into_typed()?;
    assert_eq!(final_order, "ATBE");
    assert!(
        executor.oplog_max_index(&worker_id).await? > before_read,
        "a mutating tool error must invalidate the read-only cache"
    );

    let fresh = invoke_no_stream(
        executor,
        &worker_id.agent_id,
        fingerprint,
        IdempotencyKey::fresh(),
        input,
        callers::account(fixture.context.account_id),
    )
    .await?;
    assert!(matches!(
        fresh.result,
        AgentInvocationResult::ExternalTool { result: Ok(_) }
    ));
    assert_eq!(native_order_requests.load(Ordering::SeqCst), 2);

    Ok(())
}

/// An owner of the `echo-secret` tool with a provisioned environment secret, and a trusted
/// reference to that secret.
struct SecretToolOwner {
    executor: TestWorkerExecutor,
    environment_state: Arc<TestEnvironmentStateService>,
    context: TestContext,
    caller_component: ComponentDto,
    agent: ParsedAgentKey,
    worker_id: OwnedAgentId,
    fingerprint: AgentFingerprint,
    secret: SchemaValue,
}

/// Provisions the secret `nativeSecret`, starts an executor, deploys the Rust provider and
/// starts the `native-secret` owner. With `denied`, the caller's initial permissions refuse to
/// hold the secret.
async fn start_secret_tool_owner(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    denied: bool,
) -> anyhow::Result<SecretToolOwner> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let secret_id = AgentSecretId::new();
    let path = vec!["nativeSecret".to_string()];
    environment_state.set_agent_secret(AgentSecret {
        owner: AgentSecretOwner::Environment,
        destinations: vec![],
        id: secret_id,
        environment_id: context.default_environment_id,
        path: CanonicalAgentSecretPath(path.clone()),
        revision: AgentSecretRevision::INITIAL,
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String("not-revealed".to_string())),
    });
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .update_agent_provision_config("ToolStreamingCaller", |config| {
            config.initial_permissions.lower_bound.negative.push(
                parse_polymorphic_permission(
                    "secret(test@golem/renamed-app/renamed-env) @ * : hold : nativeSecret",
                )
                .unwrap(),
            );
            if denied {
                config.initial_permissions.lower_bound.negative.push(
                    parse_polymorphic_permission("secret(?env) @ * : hold : nativeSecret").unwrap(),
                );
            }
        })
        .store()
        .await?;
    let metadata = extracted_metadata(deps, &provider.wasm_name).await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(
            rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                .bound_to("ToolStreamingCaller")
                .build(),
        ),
    );
    let agent = agent_key!("ToolStreamingCaller", "native-secret");
    let worker_id = executor
        .start_agent(&caller_component.id, agent.clone())
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    // This is trusted executor ingress: the reference names a provisioned, versioned secret,
    // rather than accepting a capability supplied as public JSON.
    let secret = SchemaValue::Secret(SecretValuePayload {
        secret_id: secret_id.0,
        environment_id: context.default_environment_id.0.into(),
        owner: golem_schema::schema::schema_value::SecretOwner::Environment,
        config_key: Some(path),
        resolved_at: jiff::Timestamp::now(),
        category: None,
    });
    Ok(SecretToolOwner {
        executor,
        environment_state,
        context,
        caller_component,
        agent,
        worker_id,
        fingerprint,
        secret,
    })
}

/// Calls `streaming echo-secret` from outside the owner with its secret, failing the tool when
/// `fail` holds.
async fn echo_secret(
    owner: &SecretToolOwner,
    fail: bool,
) -> Result<AgentInvocationOutput, WorkerExecutorError> {
    let input = filesystem_tool_input(vec![
        (
            "value",
            SchemaType::secret(Default::default()),
            owner.secret.clone(),
        ),
        bool_input("fail", fail),
    ]);
    owner
        .executor
        .invoke_external_tool(
            &owner.worker_id.agent_id,
            owner.fingerprint,
            IdempotencyKey::fresh(),
            ToolName::try_from("streaming").unwrap(),
            vec!["echo-secret".to_string()],
            input,
            InvocationContextStack::fresh(),
            callers::account(owner.context.account_id),
            None,
        )
        .await
}

/// The public request of each secret hold admission in `oplog`.
fn secret_hold_admissions(oplog: &[PublicOplogEntryWithIndex]) -> Vec<TypedSchemaValue> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) if start.function_name == SECRET_HOLD_ADMISSION_FN => {
                start.request.clone()
            }
            _ => None,
        })
        .collect()
}

#[test]
#[timeout("2m")]
async fn native_tool_secret_is_held_and_replays_without_a_secret_read(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut owner = start_secret_tool_owner(last_unique_id, deps, provider, caller, false).await?;
    let mut admitted = Vec::new();
    for fail in [false, true] {
        let output = echo_secret(&owner, fail).await;
        match output?.result {
            AgentInvocationResult::ExternalTool { result: Ok(result) } if !fail => {
                let value = *result.result.unwrap();
                assert_eq!(value.value(), &owner.secret);
                admitted.push(PublicSecretHoldAdmission { value }.into_typed_schema_value()?);
            }
            AgentInvocationResult::ExternalTool {
                result: Err(SerializableToolRpcError::RemoteToolError(error)),
            } if fail => {
                let SerializableToolError::CustomError(error) = *error else {
                    panic!("the tool fails with its declared error")
                };
                let value = error.payload;
                admitted.push(PublicSecretHoldAdmission { value }.into_typed_schema_value()?);
            }
            other => anyhow::bail!(
                "unexpected secret tool result: {:?}",
                other.redacted_debug()
            ),
        }
    }
    let oplog = owner
        .executor
        .get_oplog(&owner.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        secret_hold_admissions(&oplog),
        admitted,
        "each admission shows the inspected value with its own schema"
    );

    // The first admission succeeds, but its End is lost. Repair must resolve the
    // current owner rather than reuse the original authority target.
    let (entered, release) = owner.executor.gate_next_oplog_function_end(
        &owner.worker_id.agent_id,
        HostFunctionName::GolemToolResponseSecretHoldAdmission,
        true,
    );
    let call = echo_secret(&owner, false);
    let rename_before_repair = async {
        entered
            .await
            .expect("response admission must reach its End");
        owner.environment_state.set_environment_owner(
            owner.context.default_environment_id,
            golem_common::model::card::owner::EnvironmentOwnerPattern::Environment {
                account: "test@golem".into(),
                application: "renamed-app".try_into().unwrap(),
                environment: "renamed-env".try_into().unwrap(),
            },
        );
        release
            .send(())
            .expect("the admission End must still be waiting");
    };
    let (repaired, ()) = tokio::join!(call, rename_before_repair);
    assert!(matches!(
        repaired?.result,
        AgentInvocationResult::ExternalTool {
            result: Err(SerializableToolRpcError::Denied(_))
        }
    ));
    let live_denied = echo_secret(&owner, false).await;
    assert!(matches!(
        live_denied,
        Err(WorkerExecutorError::PermissionDenied { .. })
    ));

    owner.environment_state.set_tool_deployment(
        owner.context.default_environment_id,
        owner.caller_component.id,
        owner.caller_component.revision,
        None,
    );
    let owner_lookups_before_replay = owner.environment_state.environment_owner_calls();
    owner.environment_state.set_environment_owner(
        owner.context.default_environment_id,
        golem_common::model::card::owner::EnvironmentOwnerPattern::Environment {
            account: "test@golem".into(),
            application: "renamed-app".try_into().unwrap(),
            environment: "renamed-env".try_into().unwrap(),
        },
    );
    owner.executor = owner.executor.restart(Teardown::Drop).await?;
    let after: String = owner
        .executor
        .invoke_and_await_agent(
            &owner.caller_component,
            &owner.agent,
            "record_native_order",
            data_value!("R"),
        )
        .await?
        .into_typed()?;
    assert_eq!(after, "R");
    assert_eq!(
        owner.environment_state.environment_owner_calls(),
        owner_lookups_before_replay,
        "completed tool response admission replays after rename without ownership lookup"
    );
    let replayed = owner
        .executor
        .get_oplog(&owner.worker_id, OplogIndex::INITIAL)
        .await?;
    admitted.push(admitted[0].clone());
    assert_eq!(secret_hold_admissions(&replayed), admitted);
    assert_eq!(owner.environment_state.agent_secret_revision_calls(), 0);
    Ok(())
}

/// Awaits the only external tool invocation of the owner from the owner itself, with a result
/// decoder that expects the result that `expected` names.
async fn await_echoed_secret(owner: &SecretToolOwner, expected: &str) -> anyhow::Result<String> {
    let oplog = owner
        .executor
        .get_oplog(&owner.worker_id, OplogIndex::INITIAL)
        .await?;
    let echoes: Vec<_> = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::PendingAgentInvocation(pending) => match &pending.invocation {
                PublicAgentInvocation::ExternalTool(tool) => Some(tool.invocation_id),
                _ => None,
            },
            _ => None,
        })
        .collect();
    let [echo] = echoes[..] else {
        anyhow::bail!("expected one external tool invocation: {echoes:?}");
    };
    let id = OwnedInvocationId::new(InvocationOwner::Agent(owner.worker_id.agent_id), echo);
    let outcomes: Vec<String> = owner
        .executor
        .invoke_and_await_agent(
            &owner.caller_component,
            &owner.agent,
            "await_tool_values",
            data_value!(id.to_string(), expected, 1_u32),
        )
        .await?
        .into_typed()?;
    let [outcome] = &outcomes[..] else {
        anyhow::bail!("expected one outcome: {outcomes:?}");
    };
    Ok(outcome.clone())
}

#[test]
#[timeout("2m")]
async fn a_result_decoder_refuses_a_secret_result_before_its_secret_is_admitted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let owner = start_secret_tool_owner(last_unique_id, deps, provider, caller, false).await?;
    echo_secret(&owner, false).await?;
    assert_eq!(await_echoed_secret(&owner, "secret").await?, "a secret");

    // The owner may not hold the secret under the new name of its environment, so an admission
    // is visible as a denial.
    owner.environment_state.set_environment_owner(
        owner.context.default_environment_id,
        golem_common::model::card::owner::EnvironmentOwnerPattern::Environment {
            account: "test@golem".into(),
            application: "renamed-app".try_into().unwrap(),
            environment: "renamed-env".try_into().unwrap(),
        },
    );
    assert_eq!(await_echoed_secret(&owner, "secret").await?, "denied");
    assert_eq!(
        await_echoed_secret(&owner, "string").await?,
        "protocol error",
        "a refused result is dropped without an admission of its secret"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn native_tool_secret_hold_is_refused_without_permission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let owner = start_secret_tool_owner(last_unique_id, deps, provider, caller, true).await?;
    let output = echo_secret(&owner, false).await;
    assert!(matches!(
        output,
        Err(WorkerExecutorError::PermissionDenied { .. })
    ));
    let oplog = owner
        .executor
        .get_oplog(&owner.worker_id, OplogIndex::INITIAL)
        .await?;
    assert!(
        oplog
            .first_index_of(|entry| is_start_of(entry, ENTITY_INVOKE_FN)
                || is_start_of(entry, SECRET_HOLD_ADMISSION_FN))
            .is_none()
    );
    Ok(())
}

/// One run of `recover_accepted_unread_output` that persists its output End: whether the
/// provider acknowledges the accepted output write, whether the owner crashes after the
/// cancellation, and whether it also crashes before the acknowledgment marker.
#[derive(Clone, Copy)]
struct UnreadOutputCase {
    acknowledged: bool,
    crash: bool,
    markerless_crash: bool,
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn accepted_unread_tool_output_survives_cancellation_and_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.retry.max_attempts = 0;
            })),
            ..Default::default()
        },
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let RustProviderFixture {
        executor,
        caller: caller_component,
        ..
    } = fixture;
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    for (acknowledged, crash, markerless_crash, storage_failure) in [
        (true, false, false, false),
        (true, true, false, false),
        (false, false, false, false),
        (false, true, false, false),
        (false, true, true, false),
        (false, false, false, true),
    ] {
        let case = UnreadOutputCase {
            acknowledged,
            crash,
            markerless_crash,
        };
        let agent = agent_key!(
            "ToolStreamingCaller",
            format!("accepted-unread-{acknowledged}-{crash}-{markerless_crash}-{storage_failure}")
        );
        let worker = executor
            .start_agent_with(
                &caller_component.id,
                agent.clone(),
                checkpoints.agent_env("CALLER"),
                Vec::new(),
            )
            .await?;
        let loads = executor.instance_load_count(&worker.agent_id);
        let write_start_gate = markerless_crash.then(|| {
            executor.gate_next_replay_access_admission(
                &worker.agent_id,
                "tool-output-writer::write",
                ReplayAdmissionStage::BeforeLiveStart,
            )
        });
        let mut acceptance = (!acknowledged && !storage_failure).then(|| {
            executor.gate_next_replay_access_admission(
                &worker.agent_id,
                "tool-output-writer::write",
                ReplayAdmissionStage::AfterToolOutputAccepted,
            )
        });
        let mut failure_gate = storage_failure.then(|| {
            executor.gate_next_oplog_function_end(
                &worker.agent_id,
                HostFunctionName::GolemToolOutputWrite,
                true,
            )
        });
        let invocation = executor.invoke_and_await_agent(
            &caller_component,
            &agent,
            "recover_accepted_unread_output",
            data_value!(storage_failure),
        );
        tokio::pin!(invocation);
        let after = tokio::select! {
            result = invocation.as_mut() => panic!("invocation settled before unread checkpoint: {result:?}"),
            checkpoint = reach_unread_checkpoint(
                &executor,
                &worker,
                &mut checkpoints,
                case,
                write_start_gate,
                acceptance.as_mut(),
                failure_gate.as_mut().map(|(entered, _)| entered),
            ) => checkpoint?,
        };
        // Releasing either gate can settle the invocation before the release returns.
        // Only race invocation completion against reaching the checkpoint, not releasing it.
        if let Some(after) = after {
            executor
                .complete_promise(&executor.context.default_environment_id, &after, Vec::new())
                .await?;
        }
        if let Some((_, release)) = failure_gate {
            release
                .send(())
                .expect("output End receipt remains owned after guest cancellation");
        }
        let result = within(
            SETTLE_TIMEOUT,
            "the unread-output invocation to reach its result",
            invocation.as_mut(),
        )
        .await?;
        if storage_failure {
            let error = result.expect_err("failed output persistence must fail the owner");
            assert_failed_output_persistence(&executor, &worker, &error).await?;
            executor.delete_worker(&worker).await?;
            continue;
        }
        let output = result?.into_typed::<Vec<u8>>()?;
        assert_eq!(output, b"marker:");
        let reloaded = executor.instance_load_count(&worker.agent_id);
        if crash {
            assert!(reloaded > loads, "crash must reload the owner instance");
        }
        if markerless_crash {
            assert!(
                reloaded >= loads + 2,
                "both crashes must reconstruct the owner instance"
            );
        }
        eprintln!(
            "accepted-unread acknowledged={acknowledged} crash={crash} markerless_crash={markerless_crash}: bytes {output:?}, instance loads {loads} -> {reloaded}"
        );
        assert_reconstructed_unread_output(&executor, &worker, case).await?;
        executor.delete_worker(&worker).await?;
    }
    drop(checkpoints);
    Ok(())
}

/// Drives one case of `recover_accepted_unread_output` from its first checkpoint, through the
/// cancellation of the tool, to the promise of its second checkpoint, and checks the output
/// write and the cancellation on the way. Returns that promise, or `None` when the output End
/// failed to persist and the invocation fails instead.
async fn reach_unread_checkpoint(
    executor: &TestWorkerExecutor,
    worker: &OwnedAgentId,
    checkpoints: &mut PromiseCheckpointServer,
    case: UnreadOutputCase,
    write_start_gate: Option<ReplayAdmissionGateHandle>,
    acceptance: Option<&mut ReplayAdmissionGateHandle>,
    failure_entered: Option<&mut tokio::sync::oneshot::Receiver<()>>,
) -> anyhow::Result<Option<PromiseId>> {
    let UnreadOutputCase {
        acknowledged,
        crash,
        markerless_crash,
    } = case;
    let before = checkpoints.reach("unread-before-cancel").await?;
    wait_for_promise_checkpoint_to_await(executor, &worker.agent_id, &before).await?;
    if let Some(mut write_start_gate) = write_start_gate {
        // The checkpoint commit must not incidentally persist the output write.
        within(
            SETTLE_TIMEOUT,
            "the output write to reach its live Start gate",
            write_start_gate.entered(),
        )
        .await?;
        write_start_gate.release();
    }
    if let Some(entered) = failure_entered {
        within(
            SETTLE_TIMEOUT,
            "the output write End to reach its failure gate",
            entered,
        )
        .await??;
        executor
            .complete_promise(
                &executor.context.default_environment_id,
                &executor.promise_id(worker, before.oplog_index).await?,
                Vec::new(),
            )
            .await?;
        spin_until(
            SETTLE_TIMEOUT,
            "the dropped pending output write to reach the oplog",
            || async {
                let entries = executor.committed_oplog(worker).await?;
                Ok(
                    if entries
                        .first_index_of(|entry| {
                            matches!(entry,
                                PublicOplogEntry::Log(log) if log.message.contains("pending-output-write-dropped")
                            )
                        })
                        .is_some()
                    {
                        Ok(())
                    } else {
                        Err("no pending-output-write-dropped log".to_string())
                    },
                )
            },
        )
        .await?;
        return Ok(None);
    }
    let accepted = if let Some(acceptance) = acceptance {
        within(
            SETTLE_TIMEOUT,
            "the output write to reach its acceptance gate",
            acceptance.entered(),
        )
        .await?;
        None
    } else {
        Some(
            spin_until(
                SETTLE_TIMEOUT,
                "the accepted-unread marker to reach the oplog",
                || async {
                    let entries = executor.committed_oplog(worker).await?;
                    Ok(entries
                        .first_index_of(|entry| {
                            matches!(entry, PublicOplogEntry::Log(log)
                                if log.message.contains("accepted-unread-marker"))
                        })
                        .ok_or_else(|| "no accepted-unread marker".to_string()))
                },
            )
            .await?,
        )
    };
    if markerless_crash {
        // Acceptance appends the local write but does not commit it to storage.
        let entries = executor.committed_oplog(worker).await?;
        let write = entries
            .first_index_of(|entry| is_start_of(entry, TOOL_OUTPUT_WRITE_FN))
            .expect("accepted write before markerless crash");
        let write_call = entries.call(write);
        assert!(!write_call.ends.is_empty());
        assert!(
            write_call.deliveries.is_empty() && write_call.discards.is_empty(),
            "the first crash must retain an End with no acknowledgment marker"
        );
        executor.simulated_crash(worker).await?;
    }
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor.promise_id(worker, before.oplog_index).await?,
            Vec::new(),
        )
        .await?;
    let after = checkpoints.reach("unread-after-cancel").await?;
    wait_for_promise_checkpoint_to_await(executor, &worker.agent_id, &after).await?;
    // The caller dropped its call, so its checkpoint does not wait for the body's `End`.
    let (entries, entity_start) = spin_until(
        SETTLE_TIMEOUT,
        "the cancelled tool body to reach its End",
        || async {
            let entries = executor.committed_oplog(worker).await?;
            let entity_start = entries
                .first_index_of(|entry| is_start_of(entry, ENTITY_INVOKE_FN))
                .expect("tool entity Start");
            Ok(if entries.call(entity_start).terminal_count() > 0 {
                Ok((entries, entity_start))
            } else {
                Err("the body has no terminal".to_string())
            })
        },
    )
    .await?;
    let cancelled = assert_cooperatively_cancelled_tool_body(&entries, entity_start);
    assert!(accepted.is_none_or(|accepted| accepted < cancelled));
    if !acknowledged && !markerless_crash {
        assert!(
            !entries.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Log(log)
                if log.message.contains("accepted-unread-marker"))
            }),
            "the provider must not observe the accepted write acknowledgment"
        );
    }
    let write_start = entries
        .first_index_of(|entry| is_start_of(entry, TOOL_OUTPUT_WRITE_FN))
        .expect("accepted output has a metadata-only write Start");
    let write = entries.call(write_start);
    let write_end = write
        .ends
        .first()
        .map(|entry| entry.oplog_index)
        .expect("accepted output has a successful write End");
    assert!(write_start < write_end && write_end < cancelled);
    assert!(
        write.cancellations.is_empty(),
        "cancelling the acknowledgment must not cancel the accepted write"
    );
    let delivered = write.deliveries.len();
    let discarded = write.discards.len();
    if markerless_crash {
        // After the replay tail, delivery can race the caller's new cancellation.
        assert!(delivered + discarded <= 1);
    } else {
        assert_eq!(
            (delivered, discarded),
            if acknowledged { (1, 0) } else { (0, 1) },
            "the write must retain its exact acknowledgment disposition"
        );
    }
    eprintln!(
        "accepted-unread acknowledged={acknowledged} crash={crash} markerless_crash={markerless_crash}: accepted log {accepted:?}, entity Start {entity_start}, cancellation {cancelled}, unread promise {}",
        after.oplog_index
    );
    if crash {
        let mut regeneration = executor.gate_next_replay_access_admission(
            &worker.agent_id,
            "tool-output-writer::write",
            ReplayAdmissionStage::BeforeScope,
        );
        executor.simulated_crash(worker).await?;
        within(
            SETTLE_TIMEOUT,
            "the regenerated output write to reach its scope gate",
            regeneration.entered(),
        )
        .await?;
        // The completed entity cancellation must retain output obligations even
        // before the producer claims its historical write.
        if acknowledged {
            within(
                SETTLE_TIMEOUT,
                "the crash during regeneration to finish",
                executor.simulated_crash(worker),
            )
            .await??;
        }
        regeneration.release();
    }
    Ok(Some(executor.promise_id(worker, after.oplog_index).await?))
}

/// The output End failed to persist: the owner fails with the injected failure, and the write
/// has neither an acknowledgment nor a terminal.
async fn assert_failed_output_persistence(
    executor: &TestWorkerExecutor,
    worker: &OwnedAgentId,
    error: &anyhow::Error,
) -> anyhow::Result<()> {
    assert_worker_error!(
        *error,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::Unknown(details),
            ..
        } if details.contains("injected End append failure"),
        "the owner fails with the injected End append failure"
    );
    let entries = executor.get_oplog(worker, OplogIndex::INITIAL).await?;
    let write = entries
        .first_index_of(|entry| is_start_of(entry, TOOL_OUTPUT_WRITE_FN))
        .expect("failed output write Start");
    assert!(
        !entries.iter().any(|entry| match &entry.entry {
            PublicOplogEntry::End(end) => end.start_index == write,
            PublicOplogEntry::Cancelled(cancel) => cancel.start_index == write,
            PublicOplogEntry::CompletionDelivered(marker) => marker.start_index == write,
            PublicOplogEntry::CompletionDiscarded(marker) => marker.start_index == write,
            PublicOplogEntry::Log(log) => log.message.contains("accepted-unread-marker"),
            _ => false,
        }),
        "failed acceptance must neither acknowledge output nor fabricate a terminal"
    );
    Ok(())
}

/// After the invocation settled, the owner's oplog has one output write, one tool invocation that
/// returned cancellation, one application fail of the output before the body's `End`, and
/// attachment closures before that `End`, each selected once.
async fn assert_reconstructed_unread_output(
    executor: &TestWorkerExecutor,
    worker: &OwnedAgentId,
    case: UnreadOutputCase,
) -> anyhow::Result<()> {
    let settled = executor.get_oplog(worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        settled.count_of(|entry| is_start_of(entry, TOOL_OUTPUT_WRITE_FN)),
        1,
        "reconstruction must not append a second write"
    );
    if !case.acknowledged && !case.markerless_crash {
        assert!(
            !settled.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Log(log)
                if log.message.contains("accepted-unread-marker"))
            }),
            "reconstruction must not deliver a discarded acknowledgment"
        );
    }
    let starts = settled
        .starts_of(ENTITY_INVOKE_FN)
        .iter()
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(
        starts.len(),
        1,
        "reconstruction must not dispatch another tool invocation"
    );
    let body_end = assert_cooperatively_cancelled_tool_body(&settled, starts[0]);
    let write_start = settled
        .first_index_of(|entry| is_start_of(entry, TOOL_OUTPUT_WRITE_FN))
        .expect("accepted write");
    let write = settled.call(write_start);
    let PublicOplogEntry::Start(write_params) = &write.start.expect("accepted write Start").entry
    else {
        unreachable!("CallRecord::start holds a Start entry")
    };
    let write_request = HostRequestToolAttachmentWrite::from_value(
        write_params
            .request
            .as_ref()
            .expect("write request")
            .value(),
    )
    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let write_end = write
        .ends
        .first()
        .map(|entry| entry.oplog_index)
        .expect("accepted write End");
    let failures = settled
        .starts_of(TOOL_OUTPUT_FAIL_FN)
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) => {
                let request = HostRequestToolAttachmentFail::from_value(
                    start.request.as_ref().expect("fail request").value(),
                )
                .expect("typed fail request");
                (request.attachment == write_request.request.attachment).then_some((entry, request))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let [(failure, request)] = failures.as_slice() else {
        panic!("the output must have exactly one application fail: {failures:?}");
    };
    assert_eq!(request.reason, ByteStreamFailure::Cancelled);
    assert!(
        matches!(&failure.attribution,
            PublicOplogEntryAttribution::Entity(entity)
                if entity.invocation.start_index == starts[0]),
        "the application fail is attributed to the tool body: {failure:?}"
    );
    let failure_call = settled.call(failure.oplog_index);
    let response = failure_call.end_response::<HostResponseToolAttachmentTerminalResult>()?;
    assert_eq!(
        response.outcome,
        ToolAttachmentTerminalOutcome::Selected(ToolAttachmentTerminal::Application(
            ByteStreamCloseCause::Failed(ByteStreamFailure::Cancelled)
        ))
    );
    let failure_end = failure_call.ends[0].oplog_index;
    let delivered = failure_call
        .deliveries
        .first()
        .map(|entry| entry.oplog_index)
        .expect("application fail delivery");
    assert!(
        write_end < failure.oplog_index
            && failure.oplog_index < failure_end
            && failure_end < delivered
            && delivered < body_end,
        "the write End at {write_end}, the application fail at {}, its End at {failure_end} \
         and its delivery at {delivered} precede the body's End at {body_end}",
        failure.oplog_index
    );
    let controls = settled
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::ToolAttachmentControl(control) => Some((entry.oplog_index, control)),
            _ => None,
        })
        .collect::<Vec<_>>();
    for (position, (index, control)) in controls.iter().enumerate() {
        assert!(
            controls[..position]
                .iter()
                .all(|(_, previous)| previous.attachment != control.attachment),
            "reconstruction must not select attachment cancellation twice"
        );
        assert!(
            *index < body_end,
            "attachment closure must precede the body terminal"
        );
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn accepted_uncommitted_tool_output_is_regenerated_after_executor_loss(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let overrides = || TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.retry.max_attempts = 0;
            config.oplog.max_operations_before_commit = u64::MAX;
            config.suspend.wait_suspend_grace = Duration::from_secs(600);
        })),
        ..Default::default()
    };
    let fixture =
        RustProviderFixture::start(deps, last_unique_id, provider, caller, overrides()).await?;
    fixture.deploy(fixture.provider_deployment());
    let RustProviderFixture {
        context,
        environment_state,
        executor,
        caller: caller_component,
        ..
    } = fixture;
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent = agent_key!("ToolStreamingCaller", "accepted-uncommitted");
    let worker = executor
        .start_agent_with(
            &caller_component.id,
            agent.clone(),
            checkpoints.agent_env("CALLER"),
            Vec::new(),
        )
        .await?;
    let mut write_start = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        "tool-output-writer::write",
        ReplayAdmissionStage::BeforeLiveStart,
    );
    let mut accepted = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        "tool-output-writer::write",
        ReplayAdmissionStage::AfterToolOutputAccepted,
    );
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &caller_component,
            &agent,
            &key,
            "recover_accepted_unread_output",
            data_value!(false),
        )
        .await?;
    let before = checkpoints.reach("unread-before-cancel").await?;
    wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &before).await?;
    let before_promise = executor.promise_id(&worker, before.oplog_index).await?;
    within(
        SETTLE_TIMEOUT,
        "the output write to reach its live Start gate",
        write_start.entered(),
    )
    .await?;
    let committed = executor.stored_oplog(&worker.agent_id).await;
    write_start.release();
    within(
        SETTLE_TIMEOUT,
        "the output write to reach its acceptance gate",
        accepted.entered(),
    )
    .await?;
    assert_eq!(
        executor.stored_oplog(&worker.agent_id).await,
        committed,
        "acceptance must leave the output write buffered, not persisted"
    );
    assert!(
        !committed.iter().any(|entry| matches!(entry,
            OplogEntry::Start { function_name, .. }
                if *function_name == HostFunctionName::GolemToolOutputWrite
        )),
        "the checkpoint helper must not commit the output write"
    );

    // Restart interrupts can commit the buffered suffix; executor loss must discard it instead.
    drop(executor);
    context.wait_for_shut_down_executors().await?;
    assert_eq!(
        agent_oplog_length(deps, &context, &worker).await?,
        committed.len() as u64,
        "teardown must not persist the buffered output write"
    );

    let executor = start_with_overrides(
        deps,
        &context,
        overrides().with_environment_state(&environment_state),
    )
    .await?;
    executor.resume(&worker, true).await?;
    spin_until(
        SETTLE_TIMEOUT,
        "the reloaded owner to reach the accepted-unread marker",
        || async {
            if !executor.worker_is_loaded(&worker).await {
                return Ok(Err("the owner is not loaded".to_string()));
            }
            let entries = executor.committed_oplog(&worker).await?;
            Ok(
                if entries
                    .first_index_of(|entry| {
                        matches!(entry,
                            PublicOplogEntry::Log(log) if log.message.contains("accepted-unread-marker")
                        )
                    })
                    .is_some()
                {
                    Ok(())
                } else {
                    Err("no accepted-unread marker".to_string())
                },
            )
        },
    )
    .await?;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &before_promise,
            Vec::new(),
        )
        .await?;
    let after = checkpoints.reach("unread-after-cancel").await?;
    wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &after).await?;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor.promise_id(&worker, after.oplog_index).await?,
            Vec::new(),
        )
        .await?;
    let output = executor
        .invoke_and_await_agent_with_key(
            &caller_component,
            &agent,
            &key,
            "recover_accepted_unread_output",
            data_value!(false),
        )
        .await?
        .into_typed::<Vec<u8>>()?;
    assert_eq!(output, b"marker:");
    assert!(
        checkpoints.try_next().is_none(),
        "reconstruction must not repeat checkpoint HTTP effects"
    );
    let settled = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let writes = settled.starts_of(TOOL_OUTPUT_WRITE_FN);
    assert_eq!(writes.len(), 1, "only the regenerated write must survive");
    let write = settled.call(writes[0].oplog_index);
    assert_eq!(
        write.ends.len(),
        1,
        "the regenerated write must finish once"
    );
    assert_eq!(
        write.deliveries.len(),
        1,
        "the regenerated write acknowledgment must be delivered once"
    );
    assert!(
        write.cancellations.is_empty() && write.discards.is_empty(),
        "cancellation must not replace the acknowledged write"
    );
    assert_eq!(
        settled.count_of(|entry| matches!(entry,
            PublicOplogEntry::Log(log) if log.message.contains("accepted-unread-marker")
        )),
        1,
        "the provider must observe the write acknowledgment once"
    );
    executor.delete_worker(&worker).await?;
    drop(checkpoints);
    Ok(())
}

/// The tool calls that background work makes after its method returned run in the method's tool
/// parent, which stays open until the background work drained: the caller gets the result first,
/// then an incapable and a capable tool call complete, both live and after an executor restart
/// that replays the recorded result. Each call starts and ends between the method's
/// `AgentInvocationFinished` and its single `AgentInvocationSettled`. A second executor restart
/// after the settlement replays those calls without making them again.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn tool_calls_after_the_return_settle_between_the_result_and_settled(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default().with_agent_sockets(),
    )
    .await?;
    let mut deployment = fixture.provider_deployment();
    set_filesystem_access(&mut deployment, ToolFilesystemAccess::Allowed);
    fixture.deploy(deployment);
    let RustProviderFixture {
        mut executor,
        caller: caller_component,
        ..
    } = fixture;
    let mut promise_checkpoints = PromiseCheckpointServer::start().await?;

    for restart in [false, true] {
        let value = if restart { "replayed" } else { "live" };
        let agent_id = agent_key!(
            "ToolStreamingCaller",
            format!("tool-calls-after-return-{value}")
        );
        let worker_id = executor
            .start_agent_with(
                &caller_component.id,
                agent_id.clone(),
                promise_checkpoints.agent_env("CALLER"),
                Vec::new(),
            )
            .await?;
        let result: String = within(
            SETTLE_TIMEOUT,
            "the result to reach the caller before the background tool calls",
            executor.invoke_and_await_agent(
                &caller_component,
                &agent_id,
                "tool_calls_after_return",
                data_value!(value),
            ),
        )
        .await??
        .into_typed()?;
        assert_eq!(result, format!("returned({value})"));
        let checkpoint = promise_checkpoints.reach("tool-calls-after-return").await?;

        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let invocation = after_return_invocation(&oplog);
        let finished = after_return_finished(&oplog, &invocation)
            .expect("the result is recorded before the background tool calls");
        assert!(
            after_return_settled(&oplog, &invocation).is_empty(),
            "the method is not settled while its background work waits"
        );
        assert!(
            after_return_tool_starts(&oplog).is_empty(),
            "no tool call starts before the background work continues"
        );

        if restart {
            executor = executor.restart(Teardown::Drop).await?;
        }
        executor
            .complete_promise(
                &worker_id.environment_id,
                &executor
                    .promise_id(&worker_id, checkpoint.oplog_index)
                    .await?,
                Vec::new(),
            )
            .await?;

        let oplog = poll_until(
            RESTART_CALL_TIMEOUT,
            SETTLED_POLL_INTERVAL,
            format!("the background tool calls to reach their settlement ({value})"),
            || async {
                let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                Ok(if after_return_settled(&oplog, &invocation).is_empty() {
                    Err("the method is not settled".to_string())
                } else {
                    Ok(oplog)
                })
            },
        )
        .await?;
        let settled = after_return_settled(&oplog, &invocation);
        assert_eq!(
            settled.len(),
            1,
            "the method settles exactly once ({value})"
        );
        let settled = settled[0];
        assert!(settled > finished);
        let tool_starts = after_return_tool_starts(&oplog);
        assert_eq!(
            tool_starts.len(),
            2,
            "the incapable and the capable tool call each start once ({value})"
        );
        for start in tool_starts {
            assert!(
                finished < start && start < settled,
                "the tool call at {start} starts between the result at {finished} and the \
                 settlement at {settled} ({value})"
            );
            let ends = oplog
                .call(start)
                .ends
                .iter()
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>();
            assert!(
                ends.len() == 1 && finished < ends[0] && ends[0] < settled,
                "the tool call at {start} ends once between the result and the settlement: \
                 {ends:?} ({value})"
            );
        }
        assert_eq!(
            oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))),
            0,
            "no tool call fails ({value})"
        );
        assert_eq!(
            oplog.count_of(|entry| matches!(
                entry,
                PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(
                        &started.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.method_name.replace('-', "_") == "tool_calls_after_return"
                    )
            )),
            1,
            "the method runs once ({value})"
        );
        assert_eq!(
            executor
                .get_file_contents(&worker_id, "/after-return-capable.bin")
                .await?,
            value.as_bytes()
        );
        assert_eq!(
            executor
                .get_file_contents(&worker_id, "/after-return-incapable.txt")
                .await?,
            format!("no-stream:{value}").as_bytes()
        );

        if restart {
            // A restart after the settlement replays the tool calls that lie between the result
            // and the settlement without making them again.
            let starts = |oplog: &[PublicOplogEntryWithIndex]| {
                oplog
                    .iter()
                    .filter(|entry| matches!(entry.entry, PublicOplogEntry::Start(_)))
                    .map(|entry| entry.oplog_index)
                    .collect::<Vec<_>>()
            };
            executor = executor.restart(Teardown::Drop).await?;
            let probe: String = executor
                .invoke_and_await_agent(&caller_component, &agent_id, "replay_probe", data_value!())
                .await?
                .into_typed()?;
            assert_eq!(probe, "replayed");
            let replayed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            assert_eq!(
                starts(&replayed),
                starts(&oplog),
                "the replay after the settlement makes no durable call again"
            );
            assert_eq!(
                after_return_settled(&replayed, &invocation),
                vec![settled],
                "the replayed method keeps its single settlement"
            );
            assert_eq!(
                executor
                    .get_file_contents(&worker_id, "/after-return-capable.bin")
                    .await?,
                value.as_bytes()
            );
            assert_eq!(
                executor
                    .get_file_contents(&worker_id, "/after-return-incapable.txt")
                    .await?,
                format!("no-stream:{value}").as_bytes()
            );
        }
    }

    drop(promise_checkpoints);
    Ok(())
}

/// The invocation ID of the started `tool_calls_after_return` invocation.
fn after_return_invocation(oplog: &[PublicOplogEntryWithIndex]) -> InvocationId {
    oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name.replace('-', "_") == "tool_calls_after_return" =>
                {
                    Some(method.invocation_id)
                }
                _ => None,
            },
            _ => None,
        })
        .expect("tool_calls_after_return started")
}
