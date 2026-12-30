// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use super::generated_client_matrix::{MATRIX_OIDC_ISSUER, matrix_user};
use super::support::{
    ENTITY_INVOKE_FN, RustProviderFixture, agent_caller_text, environment_string_secret,
    extracted_metadata, merge_deployment, result_contracts, rust_provider_deployment,
    wait_for_no_active_tool_work,
};
use super::*;
use golem_common::model::AgentEvent;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::card::{
    Card, CardId, CardManagedByRuntimeDerived, InvocationWalletPin, PolymorphicPermissionPattern,
    StoredCard, parse_permission_fields, parse_polymorphic_permission,
};
use golem_common::model::component::ComponentDto;
use golem_common::model::entity::EntityInvocationRequest;
use golem_common::model::oplog::HostRequest;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::public_egress::PublicSecretHoldAdmission;
use golem_common::model::type_id::TypeId;
use golem_common::schema::tool::Tool;
use golem_schema::model::{AgentId as SchemaAgentId, CardId as SchemaCardId};
use golem_test_framework::dsl::{AgentResult, poll_until};
use golem_worker_executor::services::card::{CardService, CardState, RuntimeCardCreation};
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor::services::oplog::OplogOps;
use golem_worker_executor_test_utils::{
    EmulatedWorkerService, Teardown, TestCardService, WorkerServiceOptions,
};
use test_r::{test, timeout};
use tokio::sync::{Semaphore, mpsc};

/// The OIDC subject of the user that calls the resource matrix agents.
const RESOURCE_USER: &str = "matrix-resource-acceptance";

/// The issuer tool of the Rust provider, which derives a card from the calling agent's wallet.
const PERMISSION_ISSUER_TOOL: &str = "matrix-permission-issuer";

/// The host function that persists a card derived inside an entity.
const PERSIST_DERIVED_CARD_FN: &str = "golem::permissions::derive::persist-derived-card";

/// How often the install test reads the stored oplog while it waits for a `CardDerived`.
const CARD_DERIVED_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// How long the mutation test waits for the event of the exact snapshot load.
const SNAPSHOT_LOAD_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, FromSchema)]
struct ResourceObservation {
    secret_first_provider: String,
    secret_second_provider: String,
    secret_first_revealed: bool,
    secret_second_revealed: bool,
    secret_principal: String,
    secret_owner_agent_id: String,
    quota_provider: String,
    quota_reserved: bool,
    quota_returned_usable: bool,
    quota_original_consumed: bool,
    quota_principal: String,
    quota_owner_agent_id: String,
    permission_supported: bool,
    permission_provider: String,
    permission_same_identity: bool,
    permission_original_consumed: bool,
    permission_principal: String,
    permission_owner_agent_id: String,
    typed_values: Vec<u32>,
}

struct ResourceProvider<'a> {
    language: &'static str,
    component: &'a PrecompiledComponent,
    supports_secret: bool,
    supports_named_quota: bool,
}

struct ResourceCaller<'a> {
    language: &'static str,
    component: &'a PrecompiledComponent,
    agent_type: &'static str,
    supports_named_quota: bool,
}

/// The stored providers with their tools, and the stored callers, in fixture order.
struct StoredResourceComponents {
    providers: Vec<ComponentDto>,
    provider_tools: Vec<Vec<Tool>>,
    callers: Vec<ComponentDto>,
}

#[derive(Clone, Copy)]
enum ResourceContract {
    Secret,
    Quota,
    Permission,
    TypedStream,
}

fn root_tool_name(tool: &Tool) -> &str {
    tool.commands
        .nodes
        .first()
        .expect("tool definition has a root command")
        .name
        .as_str()
}

fn push_eq<T: std::fmt::Debug + PartialEq + ?Sized>(
    failures: &mut Vec<String>,
    path: &str,
    actual: &T,
    expected: &T,
) {
    if actual != expected {
        failures.push(format!("{path}: expected {expected:?}, got {actual:?}"));
    }
}

fn push_true(failures: &mut Vec<String>, path: &str, actual: bool) {
    if !actual {
        failures.push(format!("{path}: expected true, got false"));
    }
}

async fn assert_cleanup(
    executor: &TestWorkerExecutor,
    owned_agent_id: &OwnedAgentId,
    path: &str,
) -> Result<(), String> {
    wait_for_no_active_tool_work(executor, owned_agent_id, &format!("{path}.cleanup"))
        .await
        .map_err(|_| format!("{path}.cleanup: timed out with active resource state"))
}

fn assert_resource_contract(
    failures: &mut Vec<String>,
    contract: ResourceContract,
    observation: &ResourceObservation,
    path: &str,
    provider: &str,
    owner_agent_id: &str,
    calling_agent_text: &str,
) {
    // The provider sees the user as the original caller and the calling agent as the immediate
    // one.
    let caller = format!(
        "{}|{calling_agent_text}",
        callers::user_text(MATRIX_OIDC_ISSUER, RESOURCE_USER)
    );
    let provider = provider.to_string();
    let owner_agent_id = owner_agent_id.to_string();
    match contract {
        ResourceContract::Secret => {
            push_eq(
                failures,
                &format!("{path}.secretFirstProvider"),
                &observation.secret_first_provider,
                &provider,
            );
            push_eq(
                failures,
                &format!("{path}.secretSecondProvider"),
                &observation.secret_second_provider,
                &provider,
            );
            push_true(
                failures,
                &format!("{path}.secretFirstRevealed"),
                observation.secret_first_revealed,
            );
            push_true(
                failures,
                &format!("{path}.secretSecondRevealed"),
                observation.secret_second_revealed,
            );
            push_eq(
                failures,
                &format!("{path}.secretPrincipal"),
                &observation.secret_principal,
                &caller,
            );
            push_eq(
                failures,
                &format!("{path}.secretOwnerAgentId"),
                &observation.secret_owner_agent_id,
                &owner_agent_id,
            );
        }
        ResourceContract::Quota => {
            push_eq(
                failures,
                &format!("{path}.quotaProvider"),
                &observation.quota_provider,
                &provider,
            );
            push_true(
                failures,
                &format!("{path}.quotaReserved"),
                observation.quota_reserved,
            );
            push_true(
                failures,
                &format!("{path}.quotaReturnedUsable"),
                observation.quota_returned_usable,
            );
            push_true(
                failures,
                &format!("{path}.quotaOriginalConsumed"),
                observation.quota_original_consumed,
            );
            push_eq(
                failures,
                &format!("{path}.quotaPrincipal"),
                &observation.quota_principal,
                &caller,
            );
            push_eq(
                failures,
                &format!("{path}.quotaOwnerAgentId"),
                &observation.quota_owner_agent_id,
                &owner_agent_id,
            );
        }
        ResourceContract::Permission => {
            push_true(
                failures,
                &format!("{path}.permissionSupported"),
                observation.permission_supported,
            );
            push_eq(
                failures,
                &format!("{path}.permissionProvider"),
                &observation.permission_provider,
                &provider,
            );
            push_true(
                failures,
                &format!("{path}.permissionSameIdentity"),
                observation.permission_same_identity,
            );
            push_true(
                failures,
                &format!("{path}.permissionOriginalConsumed"),
                observation.permission_original_consumed,
            );
            push_eq(
                failures,
                &format!("{path}.permissionPrincipal"),
                &observation.permission_principal,
                &caller,
            );
            push_eq(
                failures,
                &format!("{path}.permissionOwnerAgentId"),
                &observation.permission_owner_agent_id,
                &owner_agent_id,
            );
        }
        ResourceContract::TypedStream => push_eq(
            failures,
            &format!("{path}.typedValues"),
            &observation.typed_values,
            &vec![7, 16, 28],
        ),
    }
}

async fn run_resource_contract(
    contract: ResourceContract,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    rust_provider: &PrecompiledComponent,
    rust_caller: &PrecompiledComponent,
    typescript_provider: &PrecompiledComponent,
    typescript_caller: &PrecompiledComponent,
    scala: &PrecompiledComponent,
    moonbit: &PrecompiledComponent,
    effect_provider: &PrecompiledComponent,
    effect_caller: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    environment_state.set_agent_secret(environment_string_secret(
        context.default_environment_id,
        "secret",
        "matrix-secret-value",
    ));
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_environment_state(&environment_state),
    )
    .await?;

    let providers = [
        ResourceProvider {
            language: "rust",
            component: rust_provider,
            supports_secret: true,
            supports_named_quota: true,
        },
        ResourceProvider {
            language: "typescript",
            component: typescript_provider,
            supports_secret: true,
            supports_named_quota: false,
        },
        ResourceProvider {
            language: "scala",
            component: scala,
            supports_secret: true,
            supports_named_quota: true,
        },
        ResourceProvider {
            language: "moonbit",
            component: moonbit,
            supports_secret: true,
            supports_named_quota: true,
        },
        ResourceProvider {
            language: "effect",
            component: effect_provider,
            supports_secret: true,
            supports_named_quota: true,
        },
    ];
    let callers = [
        ResourceCaller {
            language: "rust",
            component: rust_caller,
            agent_type: "RustResourceToolStreamingCaller",
            supports_named_quota: true,
        },
        ResourceCaller {
            language: "typescript",
            component: typescript_caller,
            agent_type: "TsResourceToolStreamingCaller",
            supports_named_quota: false,
        },
        ResourceCaller {
            language: "scala",
            component: scala,
            agent_type: "ScalaResourceToolStreamingCaller",
            supports_named_quota: true,
        },
        ResourceCaller {
            language: "moonbit",
            component: moonbit,
            agent_type: "MoonBitResourceToolStreamingCaller",
            supports_named_quota: true,
        },
        ResourceCaller {
            language: "effect",
            component: effect_caller,
            agent_type: "EffectToolStreamingCaller",
            supports_named_quota: true,
        },
    ];
    let stored =
        store_resource_components(&executor, &context, deps, contract, &providers, &callers)
            .await?;

    let mut failures = Vec::new();
    for (caller_index, caller) in callers.iter().enumerate() {
        for (provider_index, provider) in providers.iter().enumerate() {
            let supported = match contract {
                ResourceContract::Secret => provider.supports_secret,
                ResourceContract::Quota => {
                    caller.supports_named_quota == provider.supports_named_quota
                }
                ResourceContract::Permission => true,
                ResourceContract::TypedStream => true,
            };
            if !supported {
                continue;
            }

            let path = format!("{}->{}", caller.language, provider.language);
            let caller_component = &stored.callers[caller_index];
            environment_state.set_tool_deployment(
                context.default_environment_id,
                caller_component.id,
                caller_component.revision,
                Some(resource_deployment(
                    contract,
                    &context,
                    &stored,
                    provider_index,
                    caller.agent_type,
                )),
            );
            let agent_id = agent_key!(
                caller.agent_type,
                format!("resource-acceptance-{}-{provider_index}", caller.language)
            );
            observe_resource_pair(
                &mut failures,
                &executor,
                &context,
                contract,
                caller_component,
                &agent_id,
                &path,
                provider.language,
            )
            .await?;
        }
    }

    assert!(
        failures.is_empty(),
        "matrix client resource acceptance failures:\n{}",
        failures.join("\n")
    );
    Ok(())
}

/// Stores every provider, extracting its tools, then every caller. For the permission contract
/// each caller may derive cards from its wallet.
async fn store_resource_components(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    deps: &WorkerExecutorTestDependencies,
    contract: ResourceContract,
    providers: &[ResourceProvider<'_>],
    callers: &[ResourceCaller<'_>],
) -> anyhow::Result<StoredResourceComponents> {
    let mut stored_providers = Vec::new();
    let mut provider_tools = Vec::new();
    for provider in providers {
        stored_providers.push(
            executor
                .component_dep(&context.default_environment_id, provider.component)
                .store()
                .await?,
        );
        provider_tools.push(
            extracted_metadata(deps, &provider.component.wasm_name)
                .await?
                .tools,
        );
    }

    let mut stored_callers = Vec::new();
    for caller in callers {
        let mut component =
            executor.component_dep(&context.default_environment_id, caller.component);
        if matches!(contract, ResourceContract::Permission) {
            // The Rust issuer tool derives its card from the calling agent's wallet.
            component = component.grant(
                caller.agent_type,
                [parse_polymorphic_permission("card(*) @ * : derive : *").unwrap()],
            );
        }
        stored_callers.push(component.store().await?);
    }
    Ok(StoredResourceComponents {
        providers: stored_providers,
        provider_tools,
        callers: stored_callers,
    })
}

/// The tools of the provider at `provider_index` without the permission issuer, bound to
/// `agent_type`. For the permission contract it adds the issuer of the Rust provider.
fn resource_deployment(
    contract: ResourceContract,
    context: &TestContext,
    stored: &StoredResourceComponents,
    provider_index: usize,
    agent_type: &str,
) -> ToolDeploymentState {
    let mut deployment = ToolDeployment::new(context.account_id, &stored.providers[provider_index])
        .tools(
            stored.provider_tools[provider_index]
                .iter()
                .filter(|tool| root_tool_name(tool) != PERMISSION_ISSUER_TOOL)
                .cloned()
                .collect(),
        )
        .filesystem_access("capable-streaming", ToolFilesystemAccess::Allowed)
        .bound_to(agent_type)
        .build();
    if matches!(contract, ResourceContract::Permission) {
        let issuer_definition = stored.provider_tools[0]
            .iter()
            .find(|tool| root_tool_name(tool) == PERMISSION_ISSUER_TOOL)
            .expect("Rust provider exports matrix-permission-issuer")
            .clone();
        let mut issuer_deployment = rust_provider_deployment(
            context.account_id,
            &stored.providers[0],
            vec![issuer_definition],
        )
        .bound_to(agent_type)
        .build();
        for (index, tool) in issuer_deployment.registered_tools.values_mut().enumerate() {
            tool.type_id = TypeId::try_from(
                u32::try_from(deployment.registered_tools.len() + index + 1).unwrap(),
            )
            .unwrap();
        }
        merge_deployment(&mut deployment, issuer_deployment);
    }
    deployment
}

/// Calls the observation method of `contract` on `agent_id` and adds every mismatch, and a
/// cleanup that does not finish, to `failures`.
async fn observe_resource_pair(
    failures: &mut Vec<String>,
    executor: &TestWorkerExecutor,
    context: &TestContext,
    contract: ResourceContract,
    caller_component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    path: &str,
    provider_language: &str,
) -> anyhow::Result<()> {
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    if worker_id.environment_id != context.default_environment_id {
        failures.push(format!(
            "{path}.environment: invocation escaped its environment"
        ));
    }

    let method = match contract {
        ResourceContract::Secret => "matrix_secret_observation",
        ResourceContract::Quota => "matrix_quota_observation",
        ResourceContract::Permission => "matrix_permission_observation",
        ResourceContract::TypedStream => "matrix_typed_stream_observation",
    };
    match executor
        .invoke_and_await_agent_as_caller(
            caller_component,
            agent_id,
            matrix_user(RESOURCE_USER),
            method,
            data_value!(),
        )
        .await
    {
        Ok(value) => match value.into_typed::<ResourceObservation>() {
            Ok(observation) => {
                let calling_agent_text = agent_caller_text(
                    executor,
                    &worker_id,
                    &agent_id.agent_type,
                    context.default_environment_id,
                )
                .await?;
                assert_resource_contract(
                    failures,
                    contract,
                    &observation,
                    path,
                    provider_language,
                    &worker_id.agent_id.to_string(),
                    &calling_agent_text,
                )
            }
            Err(error) => failures.push(format!("{path}.decode: {error:#}")),
        },
        Err(error) => failures.push(format!("{path}.invoke: {error:#}")),
    }
    if let Err(error) = assert_cleanup(executor, &worker_id, path).await {
        failures.push(error);
    }
    Ok(())
}

macro_rules! resource_test {
    ($name:ident, $contract:expr) => {
        #[test]
        #[tracing::instrument]
        #[timeout("15m")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("tool_streaming_rust_provider")] rust_provider: &PrecompiledComponent,
            #[tagged_as("tool_streaming_rust_caller")] rust_caller: &PrecompiledComponent,
            #[tagged_as("tool_streaming_ts_provider")] typescript_provider: &PrecompiledComponent,
            #[tagged_as("tool_streaming_ts_caller")] typescript_caller: &PrecompiledComponent,
            #[tagged_as("tool_streaming_scala")] scala: &PrecompiledComponent,
            #[tagged_as("tool_streaming_moonbit")] moonbit: &PrecompiledComponent,
            #[tagged_as("tool_streaming_effect_provider")] effect_provider: &PrecompiledComponent,
            #[tagged_as("tool_streaming_effect_caller")] effect_caller: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            run_resource_contract(
                $contract,
                last_unique_id,
                deps,
                rust_provider,
                rust_caller,
                typescript_provider,
                typescript_caller,
                scala,
                moonbit,
                effect_provider,
                effect_caller,
            )
            .await
        }
    };
}

resource_test!(
    named_secret_follow_up_and_cleanup_across_supported_rotations,
    ResourceContract::Secret
);
resource_test!(
    quota_transfer_preserves_owner_and_environment,
    ResourceContract::Quota
);
resource_test!(
    permission_card_transfer_preserves_identity_owner_and_environment,
    ResourceContract::Permission
);
resource_test!(
    typed_streams_have_exact_values_and_cleanup_across_all_rotations,
    ResourceContract::TypedStream
);

/// A guest that receives a secret from a tool holds it after an admission, whose record names the
/// contract of the tool result. After a restart the recorded admissions replay, and the next call
/// names the same contract.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn secret_admissions_of_a_guest_call_name_the_result_contract_across_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const AGENT_TYPE: &str = "RustResourceToolStreamingCaller";
    let mut fixture =
        RustProviderFixture::start(deps, last_unique_id, provider, caller, Default::default())
            .await?;
    fixture
        .environment_state
        .set_agent_secret(environment_string_secret(
            fixture.context.default_environment_id,
            "secret",
            "matrix-secret-value",
        ));
    fixture.deploy(fixture.provider_deployment_bound_to(AGENT_TYPE));
    let agent = agent_key!(AGENT_TYPE, "guest-secret-contract");
    let owner = fixture
        .executor
        .start_agent(&fixture.caller.id, agent.clone())
        .await?;

    // Each observation exchanges the secret with the tool twice.
    exchange_secret_twice(&fixture, &agent).await?;
    let contract = check_secret_admissions(&fixture.executor, &owner, 2).await?;

    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    exchange_secret_twice(&fixture, &agent).await?;
    assert_eq!(
        check_secret_admissions(&fixture.executor, &owner, 4).await?,
        contract
    );
    Ok(())
}

async fn exchange_secret_twice(
    fixture: &RustProviderFixture,
    agent: &ParsedAgentKey,
) -> anyhow::Result<()> {
    let observation: ResourceObservation = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            agent,
            "matrix_secret_observation",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert!(observation.secret_first_revealed);
    assert!(observation.secret_second_revealed);
    Ok(())
}

/// Checks that the oplog of `owner` holds `count` secret hold admissions, that they and the tool
/// results name one contract, and that each public admission shows its value with the schema of
/// that contract. Returns the contract.
async fn check_secret_admissions(
    executor: &TestWorkerExecutor,
    owner: &OwnedAgentId,
    count: usize,
) -> anyhow::Result<OplogIndex> {
    let contracts = result_contracts(executor, &owner.agent_id).await?;
    let [(contract, Some(schema))] = contracts.schemas.iter().collect::<Vec<_>>()[..] else {
        panic!("expected one contract with a result schema")
    };
    assert_eq!(contracts.named_by_ends, vec![*contract; count]);

    let mut admissions = Vec::new();
    for (offset, entry) in executor
        .stored_oplog(&owner.agent_id)
        .await
        .into_iter()
        .enumerate()
    {
        if let OplogEntry::Start {
            function_name: HostFunctionName::GolemToolResponseSecretHoldAdmission,
            tool_contract,
            ..
        } = entry
        {
            assert_eq!(tool_contract.as_deref(), Some(contract));
            admissions.push(OplogIndex::from_u64(offset as u64 + 1));
        }
    }
    assert_eq!(admissions.len(), count);

    let public = executor.get_oplog(owner, OplogIndex::INITIAL).await?;
    for admission in admissions {
        let entry = public
            .iter()
            .find(|entry| entry.oplog_index == admission)
            .expect("the public oplog shows the admission");
        let PublicOplogEntry::Start(start) = &entry.entry else {
            panic!("the admission is a Start")
        };
        let request = start.request.as_ref().expect("the admission has a request");
        let shown = PublicSecretHoldAdmission::from_value(request.value())?.value;
        assert_eq!(shown.graph(), schema);
        let SchemaValue::Record { fields } = shown.value() else {
            panic!("the tool result is a record")
        };
        assert!(matches!(fields.last(), Some(SchemaValue::Secret(_))));
    }
    Ok(*contract)
}

#[derive(Debug, FromSchema)]
struct TypeScriptByteEvidence {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    result_terminal: String,
}

#[derive(Debug, FromSchema)]
struct ScalaByteEvidence {
    stdout: Vec<i32>,
    stderr: Vec<i32>,
    result: String,
}

#[derive(Debug, FromSchema)]
struct MoonBitByteEvidence {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    result: String,
}

/// A provider and caller of one SDK, and the caller method that reports its byte streams.
struct BytePair<'a> {
    language: &'static str,
    provider: &'a PrecompiledComponent,
    caller: &'a PrecompiledComponent,
    agent_type: &'static str,
    method: &'static str,
}

#[test]
#[tracing::instrument]
#[timeout("10m")]
async fn byte_streams_have_exact_tuples_terminals_and_cleanup(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] rust_provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] rust_caller: &PrecompiledComponent,
    #[tagged_as("tool_streaming_ts_provider")] typescript_provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_ts_caller")] typescript_caller: &PrecompiledComponent,
    #[tagged_as("tool_streaming_scala")] scala: &PrecompiledComponent,
    #[tagged_as("tool_streaming_moonbit")] moonbit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_environment_state(&environment_state),
    )
    .await?;

    let pairs = [
        BytePair {
            language: "rust",
            provider: rust_provider,
            caller: rust_caller,
            agent_type: "ToolStreamingCaller",
            method: "rust_provider_terminal_rows",
        },
        BytePair {
            language: "typescript",
            provider: typescript_provider,
            caller: typescript_caller,
            agent_type: "TsToolStreamingCaller",
            method: "dualOutputDeclaredError",
        },
        BytePair {
            language: "scala",
            provider: scala,
            caller: scala,
            agent_type: "ScalaToolStreamingCaller",
            method: "dualOutputDeclaredError",
        },
        BytePair {
            language: "moonbit",
            provider: moonbit,
            caller: moonbit,
            agent_type: "MoonBitToolStreamingCaller",
            method: "dual_output_declared_error",
        },
    ];

    let mut failures = Vec::new();
    for pair in pairs {
        let provider_component = executor
            .component_dep(&context.default_environment_id, pair.provider)
            .store()
            .await?;
        let caller_component = executor
            .component_dep(&context.default_environment_id, pair.caller)
            .store()
            .await?;
        let tools = extracted_metadata(deps, &pair.provider.wasm_name)
            .await?
            .tools;
        environment_state.set_tool_deployment(
            context.default_environment_id,
            caller_component.id,
            caller_component.revision,
            Some(
                ToolDeployment::new(context.account_id, &provider_component)
                    .tools(tools)
                    .filesystem_access("capable-streaming", ToolFilesystemAccess::Allowed)
                    .bound_to(pair.agent_type)
                    .build(),
            ),
        );

        let agent_id = agent_key!(
            pair.agent_type,
            format!("byte-acceptance-{}", pair.language)
        );
        let worker_id = executor
            .start_agent(&caller_component.id, agent_id.clone())
            .await?;
        let result = executor
            .invoke_and_await_agent(&caller_component, &agent_id, pair.method, data_value!())
            .await;
        push_byte_evidence_failures(&mut failures, pair.language, result);
        if let Err(error) = assert_cleanup(&executor, &worker_id, pair.language).await {
            failures.push(error);
        }
    }

    assert!(
        failures.is_empty(),
        "matrix byte-stream acceptance failures:\n{}",
        failures.join("\n")
    );
    Ok(())
}

/// Adds to `failures` every way in which the byte-stream evidence of `language` differs from
/// the expected tuples and terminals.
fn push_byte_evidence_failures(
    failures: &mut Vec<String>,
    language: &str,
    result: anyhow::Result<AgentResult>,
) {
    match (language, result) {
        ("rust", Ok(value)) => match value.into_typed::<Vec<String>>() {
            Ok(rows) => {
                if rows.len() != 8 {
                    failures.push(format!(
                        "rust.byteTuple: expected 8 cells, got {}: {rows:?}",
                        rows.len()
                    ));
                } else {
                    push_eq(
                        failures,
                        "rust.declaredTuple",
                        &rows[..2],
                        &["marker:".to_string(), "finished".to_string()],
                    );
                    if !rows[2].contains("Declared") {
                        failures.push(format!(
                            "rust.declaredResult: expected declared error, got {:?}",
                            rows[2]
                        ));
                    }
                    push_eq(
                        failures,
                        "rust.failedAndDroppedTuples",
                        &rows[3..7],
                        &[
                            "marker:".to_string(),
                            "stream producer failed".to_string(),
                            "false".to_string(),
                            "marker:".to_string(),
                        ],
                    );
                    // Reading the marker does not order provider finish against reader drop.
                    // Either terminal may win while the structured result still succeeds.
                    if !matches!(rows[7].as_str(), "false" | "true") {
                        failures.push(format!(
                            "rust.outputClosed: expected a boolean, got {:?}",
                            rows[7]
                        ));
                    }
                }
            }
            Err(error) => failures.push(format!("rust.decode: {error:#}")),
        },
        ("typescript", Ok(value)) => match value.into_typed::<TypeScriptByteEvidence>() {
            Ok(evidence) => {
                push_eq(
                    failures,
                    "typescript.stdout",
                    &evidence.stdout,
                    &vec![0, 127, 128, 255],
                );
                push_eq(
                    failures,
                    "typescript.stderr",
                    &evidence.stderr,
                    &vec![255, 128, 1, 2],
                );
                push_eq(
                    failures,
                    "typescript.resultTerminal",
                    &evidence.result_terminal,
                    &"declared-error".to_string(),
                );
            }
            Err(error) => failures.push(format!("typescript.decode: {error:#}")),
        },
        ("scala", Ok(value)) => match value.into_typed::<ScalaByteEvidence>() {
            Ok(evidence) => {
                push_eq(
                    failures,
                    "scala.stdout",
                    &evidence.stdout,
                    &vec![0, 127, 255],
                );
                push_eq(failures, "scala.stderr", &evidence.stderr, &vec![128, 1, 2]);
                push_eq(
                    failures,
                    "scala.resultTerminal",
                    &evidence.result,
                    &"declared:dual-expected".to_string(),
                );
            }
            Err(error) => failures.push(format!("scala.decode: {error:#}")),
        },
        ("moonbit", Ok(value)) => match value.into_typed::<MoonBitByteEvidence>() {
            Ok(evidence) => {
                push_eq(
                    failures,
                    "moonbit.stdout",
                    &evidence.stdout,
                    &b"moon-out:\x00\xff".to_vec(),
                );
                push_eq(
                    failures,
                    "moonbit.stderr",
                    &evidence.stderr,
                    &b"moon-err:\x80!".to_vec(),
                );
                push_eq(
                    failures,
                    "moonbit.resultTerminal",
                    &evidence.result,
                    &"declared:dual-expected".to_string(),
                );
            }
            Err(error) => failures.push(format!("moonbit.decode: {error:#}")),
        },
        (_, Err(error)) => failures.push(format!("{language}.invoke: {error:#}")),
        (other, Ok(_)) => failures.push(format!("unexpected byte language {other}")),
    }
}

/// A card service that holds the first two runtime card creations until the test releases
/// each, and counts every creation.
struct CountingCards {
    calls: AtomicUsize,
    entered: mpsc::Sender<(CardId, CardManagedByRuntimeDerived)>,
    release: [Semaphore; 2],
}

#[async_trait::async_trait]
impl CardService for CountingCards {
    async fn record_revoked_cards(&self, ids: &[CardId]) {
        TestCardService.record_revoked_cards(ids).await;
    }

    async fn check_cards(
        &self,
        ids: Vec<CardId>,
    ) -> Result<HashMap<CardId, CardState>, WorkerExecutorError> {
        TestCardService.check_cards(ids).await
    }

    async fn create_runtime_card(
        &self,
        card: StoredCard,
        provenance: CardManagedByRuntimeDerived,
    ) -> Result<RuntimeCardCreation, WorkerExecutorError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call < self.release.len() {
            self.entered
                .send((card.card_id(), provenance.clone()))
                .await
                .unwrap();
            self.release[call].acquire().await.unwrap().forget();
        }
        TestCardService.create_runtime_card(card, provenance).await
    }
}

/// The `golem::entity::invoke` `Start` entries of `entries` and their decoded entity requests.
async fn entity_requests(
    executor: &TestWorkerExecutor,
    owner: &OwnedAgentId,
    entries: &[OplogEntry],
) -> anyhow::Result<Vec<(OplogIndex, EntityInvocationRequest)>> {
    let active = executor.active_agent(owner).await.unwrap();
    let mut requests = Vec::new();
    for (offset, entry) in entries.iter().enumerate() {
        if let OplogEntry::Start {
            function_name,
            request: Some(payload),
            ..
        } = entry
            && function_name.to_string() == ENTITY_INVOKE_FN
        {
            let HostRequest::EntityInvocation(request) = active
                .execution()
                .oplog()
                .download_payload(payload.clone())
                .await
                .map_err(anyhow::Error::msg)?
            else {
                panic!("expected entity request")
            };
            let metadata = desert_rust::deserialize::<EntityInvocationRequest>(&request.metadata)?;
            requests.push((OplogIndex::from_u64(offset as u64 + 1), metadata));
        }
    }
    Ok(requests)
}

/// The entity requests of the permission issuer tool in `entries`.
async fn issuers(
    executor: &TestWorkerExecutor,
    owner: &OwnedAgentId,
    entries: &[OplogEntry],
) -> anyhow::Result<Vec<(OplogIndex, EntityInvocationRequest)>> {
    Ok(entity_requests(executor, owner, entries)
        .await?
        .into_iter()
        .filter(|(_, request)| request.entity.name() == PERMISSION_ISSUER_TOOL)
        .collect())
}

/// The oplog index of the first entry of `entries` that `predicate` accepts. Panics when there
/// is none.
fn stored_index_of(entries: &[OplogEntry], predicate: impl Fn(&OplogEntry) -> bool) -> OplogIndex {
    OplogIndex::from_u64(entries.iter().position(predicate).unwrap() as u64 + 1)
}

/// The wallet pin of the last `AgentInvocationStarted` of `entries`. Panics when there is none.
fn last_wallet_pin(entries: &[OplogEntry]) -> &InvocationWalletPin {
    entries
        .iter()
        .rev()
        .find_map(|entry| match entry {
            OplogEntry::AgentInvocationStarted { wallet_pin, .. } => Some(wallet_pin.as_ref()),
            _ => None,
        })
        .unwrap()
}

fn is_card_derived(entry: &OplogEntry) -> bool {
    matches!(entry, OplogEntry::CardDerived { .. })
}

/// The `persist-derived-card` `Start` entries inside an entity, in oplog order.
fn derive_starts(entries: &[OplogEntry]) -> Vec<OplogIndex> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(offset, entry)| {
            matches!(entry, OplogEntry::Start { function_name, parent_start_index: Some(_), .. }
                if function_name.to_string() == PERSIST_DERIVED_CARD_FN)
            .then_some(OplogIndex::from_u64(offset as u64 + 1))
        })
        .collect()
}

/// The two derive calls of the parallel issuance, in the order their `Start` was recorded,
/// and the cards they derived.
struct IssuedDerivations {
    first_derive_start: OplogIndex,
    second_derive_start: OplogIndex,
    first_card: CardId,
    second_card: CardId,
}

/// The `AgentInvocationStarted` of a primary invocation and its wallet pin.
struct PrimaryInvocation {
    start: OplogIndex,
    wallet_pin: InvocationWalletPin,
}

fn primary_invocation(recorded: &[OplogEntry], key: &InvocationId) -> PrimaryInvocation {
    recorded
        .iter()
        .enumerate()
        .find_map(|(offset, entry)| match entry {
            OplogEntry::AgentInvocationStarted {
                invocation_id,
                wallet_pin,
                ..
            } if invocation_id == key => Some(PrimaryInvocation {
                start: OplogIndex::from_u64(offset as u64 + 1),
                wallet_pin: wallet_pin.as_ref().clone(),
            }),
            _ => None,
        })
        .unwrap()
}

/// The recorded history after both invocations, and the positions that replay checks.
struct RecordedOrder {
    recorded: Vec<OplogEntry>,
    first_parent: OplogIndex,
    first_audit: OplogIndex,
    second_audit: OplogIndex,
    expected_second_card: StoredCard,
    /// The runtime card creations of the original run.
    writes: usize,
}

#[test]
#[timeout("120s")]
async fn gol838_entity_install_definitions_survive_next_primary_pin_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment = Arc::new(TestEnvironmentStateService::default());
    environment.set_agent_secret(environment_string_secret(
        context.default_environment_id,
        "secret",
        "matrix-secret-value",
    ));
    let (entered, mut derivations) = mpsc::channel(2);
    let cards = Arc::new(CountingCards {
        calls: AtomicUsize::new(0),
        entered,
        release: std::array::from_fn(|_| Semaphore::new(0)),
    });
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::Disabled
        })),
        environment_state_service: Some(environment.clone()),
        create_card_service: Some(Arc::new({
            let cards = cards.clone();
            move || cards.clone()
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        // The Rust issuer tool derives its card from the calling agent's wallet.
        .grant(
            "RustResourceToolStreamingCaller",
            [parse_polymorphic_permission("card(*) @ * : derive : *").unwrap()],
        )
        .store()
        .await?;
    let metadata = extracted_metadata(deps, &provider.wasm_name).await?;
    environment.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(
            rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                .bound_to("RustResourceToolStreamingCaller")
                .build(),
        ),
    );
    let agent = agent_key!(
        "RustResourceToolStreamingCaller",
        "entity-install-before-primary-pin"
    );
    let worker = executor
        .start_agent(&caller_component.id, agent.clone())
        .await?;
    let id = CardId(uuid::Uuid::from_u128(1));
    let card = StoredCard::Concrete(Card {
        card_id: id,
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    });
    TestCardService
        .create_runtime_card(
            card.clone(),
            CardManagedByRuntimeDerived {
                environment_id: context.default_environment_id,
                agent_id: worker.agent_id,
                invocation_key: InvocationId(uuid::Uuid::new_v4()),
                oplog_index: OplogIndex::INITIAL,
            },
        )
        .await?;
    let first = IdempotencyKey::fresh();
    let second = IdempotencyKey::fresh();

    let issued = issue_while_installing(
        &executor,
        &cards,
        &mut derivations,
        &caller_component,
        &worker,
        &agent,
        &first,
        &card,
        id,
    )
    .await?;
    assert!(
        executor
            .invoke_and_await_agent_with_key(
                &caller_component,
                &agent,
                &second,
                "matrix_permission_observation",
                data_value!()
            )
            .await?
            .into_typed::<ResourceObservation>()?
            .permission_same_identity
    );
    let order = assert_recorded_order(
        &executor, &cards, &worker, &first, &second, &card, id, &issued,
    )
    .await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;

    let executor = start_with_overrides(deps, &context, overrides).await?;
    replay_with_held_audit_lookups(
        &executor,
        &cards,
        &caller_component,
        &worker,
        &agent,
        &issued,
        &order,
    )
    .await?;
    executor.commit_oplog(&worker.agent_id).await?;
    let recovered = executor.stored_oplog(&worker.agent_id).await;
    assert_eq!(&recovered[..order.recorded.len()], &order.recorded);
    let last_pin = last_wallet_pin(&recovered);
    assert_eq!(last_pin.wallet_token.generation, 1);
    assert!(last_pin.pinned_card_ids.contains(&id));
    // Only the new live invocation derives another card; completed replay must not write one.
    assert_eq!(cards.calls.load(Ordering::SeqCst), order.writes + 1);
    let active = executor.active_agent(&worker).await.unwrap();
    assert!(active.primary().get_wallet_cards().await?.contains(&card));
    Ok(())
}

/// Runs `matrix_parallel_permission_issuance` under `first`. While both issuer bodies hold
/// their derivation in the card service, the card is queued for install; the body that
/// derives second records its derivation and audit and is held before its derivation returns
/// to the guest until the other derivation is recorded too.
async fn issue_while_installing(
    executor: &TestWorkerExecutor,
    cards: &CountingCards,
    derivations: &mut mpsc::Receiver<(CardId, CardManagedByRuntimeDerived)>,
    caller_component: &ComponentDto,
    worker: &OwnedAgentId,
    agent: &ParsedAgentKey,
    first: &IdempotencyKey,
    card: &StoredCard,
    id: CardId,
) -> anyhow::Result<IssuedDerivations> {
    let mut body = executor.gate_next_entity_body_start(&worker.agent_id);
    let invocation = executor.invoke_and_await_agent_with_key(
        caller_component,
        agent,
        first,
        "matrix_parallel_permission_issuance",
        data_value!(),
    );
    let install = async {
        within(CALL_TIMEOUT, "the first issuer body start", body.entered()).await?;
        let (first_card, first_derive) = within(
            CALL_TIMEOUT,
            "the first card derivation",
            derivations.recv(),
        )
        .await?
        .unwrap();
        executor.commit_oplog(&worker.agent_id).await?;
        let entries = executor.stored_oplog(&worker.agent_id).await;
        let first_starts = derive_starts(&entries);
        assert_eq!(first_starts.len(), 1);
        let first_start = first_starts[0];
        assert_eq!(first_derive.agent_id, worker.agent_id);
        let issuer = issuers(executor, worker, &entries).await?;
        assert_eq!(issuer.len(), 2);
        assert!(
            issuer[0]
                .1
                .authority_wallet
                .iter()
                .any(|parent| parent.card_id() > id)
        );
        assert!(!issuer[0].1.authority_wallet.contains(card));
        assert!(!issuer[1].1.authority_wallet.contains(card));
        executor
            .queue_card_install(&worker.agent_id, card.clone())
            .await?;
        body.release();
        let (second_card, second_derive) = within(
            CALL_TIMEOUT,
            "the second card derivation",
            derivations.recv(),
        )
        .await?
        .unwrap();
        assert_ne!(first_card, second_card);
        assert_eq!(second_derive.agent_id, worker.agent_id);
        executor.commit_oplog(&worker.agent_id).await?;
        let starts = derive_starts(&executor.stored_oplog(&worker.agent_id).await);
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[0], first_start);
        let second_start = starts[1];
        // The body that derives second records its derivation and audit first, while the
        // other body waits in the card service. Its derivation must reach the guest only after
        // the other derivation's End: otherwise that delivery is recorded before the other
        // derivation ends, and replay then cannot end that derivation while the restart below
        // holds this body at its audit lookup. The other derivation's audit must follow that
        // delivery. Holding the commit of this audit, with its position already assigned, lets
        // the other derivation reserve its End first. Holding that End's receipt keeps the other
        // derivation from its audit until this body has observed its result, which the hold of
        // this body's completion signals. The body's End then follows the other audit.
        let mut second_audit_commit = executor
            .gate_before_next_oplog_commit(&worker.agent_id, is_card_derived)
            .await;
        let mut second_completion = executor
            .gate_next_live_entity_body_completion(&worker.agent_id, PERMISSION_ISSUER_TOOL);
        cards.release[1].add_permits(1);
        within(
            CALL_TIMEOUT,
            "the commit of the second derivation's audit",
            second_audit_commit.entered(),
        )
        .await?;
        assert!(
            matches!(second_audit_commit.entry(), OplogEntry::CardDerived { card, .. } if card.card_id() == second_card),
            "the first audit after the release is the second derivation's"
        );
        let (first_end, release_first_end) = executor.gate_oplog_function_end_at(
            &worker.agent_id,
            HostFunctionName::GolemPermissionsDerivePersist,
            first_start,
            false,
        );
        cards.release[0].add_permits(1);
        within(
            CALL_TIMEOUT,
            "the End of the first card derivation",
            first_end,
        )
        .await??;
        second_audit_commit.release();
        within(
            CALL_TIMEOUT,
            "the completion of the second issuer body",
            second_completion.entered(),
        )
        .await?;
        release_first_end.send(()).unwrap();
        let agent_id = &worker.agent_id;
        poll_until(
            CALL_TIMEOUT,
            CARD_DERIVED_POLL_INTERVAL,
            "the CardDerived of the first card",
            || async move {
                Ok(
                    if executor.stored_oplog(agent_id).await.iter().any(|entry| {
                        matches!(entry, OplogEntry::CardDerived { card, .. } if card.card_id() == first_card)
                    }) {
                        Ok(())
                    } else {
                        Err("no CardDerived of the first card".to_string())
                    },
                )
            },
        )
        .await?;
        second_completion.release();
        anyhow::Ok(IssuedDerivations {
            first_derive_start: first_start,
            second_derive_start: second_start,
            first_card,
            second_card,
        })
    };
    let (result, installed) = tokio::join!(invocation, install);
    let issued = installed?;
    assert!(result?.into_typed::<bool>()?);
    Ok(issued)
}

/// The issuer requests before the install do not hold the card and the one after does; only
/// the second primary pins the card. The recorded order is: first derive, install queued and
/// installed, second derive and its audit, first derive end, delivery of the second derivation,
/// first derive audit, second body end, then the second primary.
async fn assert_recorded_order(
    executor: &TestWorkerExecutor,
    cards: &CountingCards,
    worker: &OwnedAgentId,
    first: &IdempotencyKey,
    second: &IdempotencyKey,
    card: &StoredCard,
    id: CardId,
    issued: &IssuedDerivations,
) -> anyhow::Result<RecordedOrder> {
    let derived = issued.first_derive_start;
    let second_derived = issued.second_derive_start;
    executor.commit_oplog(&worker.agent_id).await?;
    let recorded = executor.stored_oplog(&worker.agent_id).await;
    let issuer = issuers(executor, worker, &recorded).await?;
    assert_eq!(issuer.len(), 3);
    assert!(!issuer[0].1.authority_wallet.contains(card));
    assert!(!issuer[1].1.authority_wallet.contains(card));
    assert!(issuer[2].1.authority_wallet.contains(card));
    let p1 = primary_invocation(
        &recorded,
        &executor
            .external_invocation_key(
                &worker.agent_id,
                first,
                "matrix_parallel_permission_issuance",
            )
            .await?,
    );
    let p2 = primary_invocation(
        &recorded,
        &executor
            .external_invocation_key(&worker.agent_id, second, "matrix_permission_observation")
            .await?,
    );
    assert!(!p1.wallet_pin.pinned_card_ids.contains(&id));
    assert!(p2.wallet_pin.pinned_card_ids.contains(&id));
    assert_eq!(p2.wallet_pin.wallet_token.generation, 1);

    let queued = stored_index_of(
        &recorded,
        |entry| matches!(entry, OplogEntry::CardEventQueued { event, .. } if event.card_id() == id),
    );
    let installed = stored_index_of(
        &recorded,
        |entry| matches!(entry, OplogEntry::CardInstalled { card: value, wallet_generation: 1, .. } if value.as_ref() == card),
    );
    let parent_of = |start: OplogIndex| match &recorded[(u64::from(start) - 1) as usize] {
        OplogEntry::Start {
            parent_start_index: Some(parent),
            function_name,
            ..
        } if function_name.to_string() == PERSIST_DERIVED_CARD_FN => *parent,
        entry => panic!("expected genuine entity derive Start at {start}, got {entry:?}"),
    };
    let first_parent = parent_of(derived);
    let second_parent = parent_of(second_derived);
    assert_ne!(first_parent, second_parent);
    let clock = stored_index_of(
        &recorded,
        |entry| matches!(entry, OplogEntry::Start { function_name: HostFunctionName::WallClockNow, parent_start_index: Some(parent), .. } if *parent == second_parent),
    );
    let first_end = stored_index_of(
        &recorded,
        |entry| matches!(entry, OplogEntry::End { start_index, .. } if *start_index == derived),
    );
    let second_end = stored_index_of(
        &recorded,
        |entry| matches!(entry, OplogEntry::End { start_index, .. } if *start_index == second_derived),
    );
    let first_audit = stored_index_of(
        &recorded,
        |entry| matches!(entry, OplogEntry::CardDerived { card, entity_parent_start_index: Some(parent), wallet_generation: 1, .. } if card.card_id() == issued.first_card && *parent == first_parent),
    );
    let second_audit = stored_index_of(
        &recorded,
        |entry| matches!(entry, OplogEntry::CardDerived { card, entity_parent_start_index: Some(parent), wallet_generation: 1, .. } if card.card_id() == issued.second_card && *parent == second_parent),
    );
    let second_body_end = stored_index_of(
        &recorded,
        |entry| matches!(entry, OplogEntry::End { start_index, .. } if *start_index == second_parent),
    );
    let second_delivery = stored_index_of(
        &recorded,
        |entry| matches!(entry, OplogEntry::CompletionDelivered { start_index, .. } if *start_index == second_derived),
    );
    assert_eq!(second_audit, second_end.next());
    assert!(
        p1.start < first_parent
            && first_parent < derived
            && derived < queued
            && queued < installed
            && installed < clock
            && clock < second_derived
            && second_derived < second_end
            && second_end < second_audit
            && second_audit < first_end
            && first_end < second_delivery
            && second_delivery < first_audit
            && first_audit < second_body_end
            && second_body_end < p2.start
    );
    assert!(
        !recorded
            .iter()
            .any(|entry| matches!(entry, OplogEntry::Snapshot { .. }))
    );
    let writes = cards.calls.load(Ordering::SeqCst);
    assert_eq!(writes, 3);
    let expected_second_card = match &recorded[(u64::from(second_audit) - 1) as usize] {
        OplogEntry::CardDerived { card, .. } => card.as_ref().clone(),
        _ => unreachable!(),
    };
    Ok(RecordedOrder {
        recorded,
        first_parent,
        first_audit,
        second_audit,
        expected_second_card,
        writes,
    })
}

/// Replay holds the first issuer body at its claim and the second at its audit lookup: the
/// second derivation is still pending after its audit is reached. The second body's delivery
/// precedes the first audit, so replay reaches the first body's audit lookup only after the
/// second body continues; the second derivation is then settled, without a new card creation.
async fn replay_with_held_audit_lookups(
    executor: &TestWorkerExecutor,
    cards: &CountingCards,
    caller_component: &ComponentDto,
    worker: &OwnedAgentId,
    agent: &ParsedAgentKey,
    issued: &IssuedDerivations,
    order: &RecordedOrder,
) -> anyhow::Result<()> {
    let second_card = issued.second_card;
    let first_claim =
        executor.gate_entity_reconstruction_claim_at(&worker.agent_id, order.first_parent);
    let second_body = executor.gate_next_entity_body_start(&worker.agent_id);
    let invocation = executor.invoke_and_await_agent(
        caller_component,
        agent,
        "matrix_permission_observation",
        data_value!(),
    );
    let replay = async {
        let mut first_claim = first_claim;
        let mut second_body = second_body;
        assert_eq!(
            within(
                CALL_TIMEOUT,
                "the claim of the first issuer body",
                first_claim.entered()
            )
            .await?,
            order.first_parent
        );
        within(
            CALL_TIMEOUT,
            "the start of the second issuer body",
            second_body.entered(),
        )
        .await?;
        let active = executor.active_agent(worker).await.unwrap();
        let execution = active.execution();
        let (horizon, _, _) = execution.test_pending_card_derivation(second_card).await?;
        let (first_lookup, release_first) = executor
            .gate_next_runtime_card_audit_lookup(&worker.agent_id, issued.first_derive_start);
        let (second_lookup, release_second) = executor
            .gate_next_runtime_card_audit_lookup(&worker.agent_id, issued.second_derive_start);
        second_body.release();
        within(
            CALL_TIMEOUT,
            "the audit lookup of the second derivation",
            second_lookup,
        )
        .await??;
        let (observed_horizon, cursor, pending) =
            execution.test_pending_card_derivation(second_card).await?;
        assert_eq!(observed_horizon, horizon);
        assert!(cursor >= order.second_audit);
        assert_eq!(pending, Some((order.expected_second_card.clone(), 1)));
        release_second.send(()).unwrap();
        first_claim.release();
        within(
            CALL_TIMEOUT,
            "the audit lookup of the first derivation",
            first_lookup,
        )
        .await??;
        let (observed_horizon, cursor, pending) =
            execution.test_pending_card_derivation(second_card).await?;
        assert_eq!(observed_horizon, horizon);
        assert!(cursor >= order.first_audit);
        assert_eq!(pending, None);
        assert_eq!(cards.calls.load(Ordering::SeqCst), order.writes);
        release_first.send(()).unwrap();
        anyhow::Ok(())
    };
    let (result, ()) = tokio::try_join!(invocation, replay)?;
    assert!(
        result
            .into_typed::<ResourceObservation>()?
            .permission_same_identity
    );
    Ok(())
}

#[test]
#[timeout("180s")]
async fn gol838_entity_mutations_reconstruct_from_oplog_and_exact_snapshot_oplog_install(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    entity_mutation_reconstructs(last_unique_id, deps, provider, caller, false, false).await
}

#[test]
#[timeout("180s")]
async fn gol838_entity_mutations_reconstruct_from_oplog_and_exact_snapshot_oplog_revoke(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    entity_mutation_reconstructs(last_unique_id, deps, provider, caller, false, true).await
}

#[test]
#[timeout("180s")]
async fn gol838_entity_mutations_reconstruct_from_oplog_and_exact_snapshot_snapshot_install(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    entity_mutation_reconstructs(last_unique_id, deps, provider, caller, true, false).await
}

#[test]
#[timeout("180s")]
async fn gol838_entity_mutations_reconstruct_from_oplog_and_exact_snapshot_snapshot_revoke(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    entity_mutation_reconstructs(last_unique_id, deps, provider, caller, true, true).await
}

/// The `wallet-mutation` entity tool installs a card queued during its body into a target
/// agent, or with `revoke` revokes it. The mutation reconstructs from the oplog, or with
/// `snapshot` from the exact snapshot after it, without sending or revoking again.
async fn entity_mutation_reconstructs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    snapshot: bool,
    revoke: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment = Arc::new(TestEnvironmentStateService::default());
    let cards = Arc::new(crate::hot_update::SaveHookCardService::default());
    // Count source sends; the target does not execute in this test.
    let worker_service = EmulatedWorkerService::start(
        WorkerServiceOptions::default().accept_card_transfers_without_delivery(),
    )
    .await?;
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(move |config| {
            config.oplog.default_snapshotting = if snapshot {
                SnapshotPolicy::EveryNInvocation { count: 1 }
            } else {
                SnapshotPolicy::Disabled
            };
        })),
        environment_state_service: Some(environment.clone()),
        create_card_service: Some(Arc::new({
            let cards = cards.clone();
            move || cards.clone()
        })),
        ..Default::default()
    }
    .with_worker_service(&worker_service);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let component = executor
        .component_dep(&context.default_environment_id, caller)
        .update_agent_provision_config("WalletRecoveryProbe", |config| {
            let grants = &mut config.initial_permissions.lower_bound.positive;
            grants.retain(|grant| !matches!(grant, PolymorphicPermissionPattern::Config(_)));
            grants
                .push(parse_polymorphic_permission("config(?agent) @ * : read : control").unwrap());
            // The entity tool runs on this agent's wallet: it revokes the queued card, or
            // installs it into the target.
            let card_verb = if revoke { "revoke" } else { "install" };
            grants.push(
                parse_polymorphic_permission(&format!("card(*) @ * : {card_verb} : *")).unwrap(),
            );
        })
        .store()
        .await?;
    let metadata = extracted_metadata(deps, &provider.wasm_name).await?;
    environment.set_tool_deployment(
        context.default_environment_id,
        component.id,
        component.revision,
        Some(
            rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                .bound_to("WalletRecoveryProbe")
                .build(),
        ),
    );
    let agent = agent_key!(
        "WalletRecoveryProbe",
        format!("mutation-{snapshot}-{revoke}")
    );
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let owner = worker.clone();
    let id = CardId::new();
    let schema_id = SchemaCardId { uuid: id.0 };
    let card = StoredCard::Concrete(Card {
        card_id: id,
        parent_ids: Vec::new(),
        lower_positive: vec![
            parse_permission_fields("config", "*/*/*/*/*", "*", "read", "probe").unwrap(),
        ],
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    });
    cards
        .create_runtime_card(
            card.clone(),
            CardManagedByRuntimeDerived {
                environment_id: context.default_environment_id,
                agent_id: worker.agent_id,
                invocation_key: InvocationId(uuid::Uuid::new_v4()),
                oplog_index: OplogIndex::INITIAL,
            },
        )
        .await?;
    // A card is installed only on an agent that exists.
    let target = if revoke {
        None
    } else {
        let target = executor
            .start_agent(&component.id, agent_key!("WalletRecoveryProbe", "target"))
            .await?;
        Some(SchemaAgentId {
            uuid: target.agent_id.as_uuid(),
        })
    };

    let mut body = executor.gate_next_entity_body_start(&worker.agent_id);
    let invocation = executor.invoke_and_await_agent(
        &component,
        &agent,
        "change",
        data_value!(schema_id, target),
    );
    let install = async {
        within(
            CALL_TIMEOUT,
            "the wallet-mutation body start",
            body.entered(),
        )
        .await?;
        executor
            .queue_card_install(&worker.agent_id, card.clone())
            .await?;
        body.release();
        anyhow::Ok(())
    };
    let (result, ()) = tokio::try_join!(invocation, install)?;
    assert_eq!(
        result.into_typed::<(bool, u64, bool, bool)>()?,
        (false, 2, true, true)
    );

    executor.commit_oplog(&worker.agent_id).await?;
    let entries = executor.stored_oplog(&worker.agent_id).await;
    let (entity_start, payload) = entries
        .iter()
        .enumerate()
        .find_map(|(offset, entry)| match entry {
            OplogEntry::Start {
                function_name,
                request: Some(payload),
                ..
            } if function_name.to_string() == ENTITY_INVOKE_FN => {
                Some((OplogIndex::from_u64(offset as u64 + 1), payload.clone()))
            }
            _ => None,
        })
        .unwrap();
    let active = executor.active_agent(&owner).await.unwrap();
    let HostRequest::EntityInvocation(request) = active
        .execution()
        .oplog()
        .download_payload(payload)
        .await
        .map_err(anyhow::Error::msg)?
    else {
        panic!("expected real entity request");
    };
    let request = desert_rust::deserialize::<EntityInvocationRequest>(&request.metadata)?;
    assert_eq!(request.entity.name(), "wallet-mutation");
    assert!(
        !request
            .authority_wallet
            .iter()
            .any(|card| card.card_id() == id)
    );
    drop(active);
    let installed = stored_index_of(&entries, |entry| {
        matches!(entry,
        OplogEntry::CardInstalled { card: value, wallet_generation: 1, .. }
            if value.as_ref() == &card)
    });
    let clock = stored_index_of(&entries, |entry| {
        matches!(entry,
        OplogEntry::Start { function_name: HostFunctionName::WallClockNow,
            parent_start_index: Some(parent), .. } if *parent == entity_start)
    });
    assert!(entity_start < installed && installed < clock);
    let mutation_name = if revoke {
        HostFunctionName::GolemPermissionsRevokePersist
    } else {
        HostFunctionName::GolemPermissionsInstallTransfer
    };
    assert!(entries.iter().any(|entry| matches!(entry,
        OplogEntry::Start { function_name, parent_start_index: Some(parent), .. }
            if *function_name == mutation_name && *parent == entity_start)));
    assert_eq!(
        entries
            .iter()
            .filter(|entry| match entry {
                OplogEntry::CardRevokedCascade {
                    revoked_card_ids,
                    local_wallet_generation: 2,
                    entity_parent_start_index,
                    ..
                } if revoke =>
                    revoked_card_ids == &[id] && *entity_parent_start_index == Some(entity_start),
                OplogEntry::CardTransferStarted {
                    card_id,
                    source_wallet_generation: 2,
                    entity_parent_start_index,
                    ..
                } if !revoke => *card_id == id && *entity_parent_start_index == Some(entity_start),
                _ => false,
            })
            .count(),
        1
    );

    let selected = if snapshot {
        let selected = executor
            .wait_for_snapshot_after(&worker, entity_start, SETTLE_TIMEOUT)
            .await?;
        let records = executor.stored_oplog(&worker.agent_id).await;
        let OplogEntry::Snapshot {
            active_cards,
            wallet_generation,
            ..
        } = &records[selected.as_u64() as usize - 1]
        else {
            panic!("expected selected snapshot");
        };
        assert_eq!(*wallet_generation, 2);
        assert!(!active_cards.iter().any(|card| card.card_id() == id));
        Some(selected)
    } else {
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &agent, "observe", data_value!(schema_id),)
                .await?
                .into_typed::<(bool, u64, bool, bool)>()?,
            (false, 2, true, true)
        );
        None
    };
    executor.commit_oplog(&worker.agent_id).await?;
    let recorded = executor.stored_oplog(&worker.agent_id).await;
    if !snapshot {
        assert!(
            !recorded
                .iter()
                .any(|entry| matches!(entry, OplogEntry::Snapshot { .. }))
        );
        let pin = last_wallet_pin(&recorded);
        assert_eq!(pin.wallet_token.generation, 2);
        assert!(!pin.pinned_card_ids.contains(&id));
    }
    let sends = worker_service.card_transfers().len();
    let revokes = cards.revoke_calls.load(Ordering::SeqCst);
    assert_eq!(sends, usize::from(!revoke));
    assert_eq!(revokes, usize::from(revoke));

    let executor = executor.restart(Teardown::Shutdown).await?;
    let mut events = executor.capture_output(&worker).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &agent, "observe", data_value!(schema_id),)
            .await?
            .into_typed::<(bool, u64, bool, bool)>()?,
        (false, 2, true, true)
    );
    if let Some(selected) = selected {
        let loaded = within(SNAPSHOT_LOAD_TIMEOUT, "the exact snapshot load", async {
            while let Some(event) = events.recv().await {
                match AgentEvent::try_from(event) {
                    Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                        return snapshot_index;
                    }
                    Ok(AgentEvent::SnapshotRecoveryFailed { error, .. }) => {
                        panic!("snapshot recovery failed: {error}")
                    }
                    _ => {}
                }
            }
            panic!("missing exact snapshot load");
        })
        .await?;
        assert_eq!(loaded, selected);
    }
    executor.commit_oplog(&worker.agent_id).await?;
    let recovered = executor.stored_oplog(&worker.agent_id).await;
    assert_eq!(&recovered[..recorded.len()], &recorded);
    assert_eq!(worker_service.card_transfers().len(), sends);
    assert_eq!(cards.revoke_calls.load(Ordering::SeqCst), revokes);
    Ok(())
}
