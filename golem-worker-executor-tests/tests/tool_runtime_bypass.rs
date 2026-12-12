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

use crate::Tracing;
use async_trait::async_trait;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use golem_common::agent_key;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent::extraction::{
    ExtractedComponentMetadata, extract_component_metadata,
};
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretRevision, CanonicalAgentSecretPath,
};
use golem_common::model::component::{ComponentDto, ComponentId, ComponentName, ComponentRevision};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::payload::types::{SerializableToolError, SerializableToolRpcError};
use golem_common::model::oplog::{OplogIndex, PublicOplogEntryAttribution};
use golem_common::model::quota::{Reservation, ResourceName};
use golem_common::model::tool::{
    ConfigKeyScope, SecretKeyScope, ToolBindingOwner, ToolDeploymentState, ToolFilesystemAccess,
    ToolName, ToolProvisionConfig,
};
use golem_common::model::tool_middleware::{
    CompiledToolMiddlewareChain, CompiledToolMiddlewareOccurrence, RegisteredToolMiddleware,
    ToolMiddlewareName, ToolMiddlewareSource,
};
use golem_common::model::{
    AgentFingerprint, AgentId, AgentInvocationResult, IdempotencyKey, OwnedAgentId, PromiseId,
};
use golem_common::schema::tool::compatibility::{
    ToolCompatibilityMode, compile_tool_compatibility,
};
use golem_common::schema::tool::{Tool, ToolMiddleware, ToolMiddlewareScope};
use golem_common::schema::{FromSchema, SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};
use golem_service_base::model::agent_secret::AgentSecret;
use golem_test_framework::dsl::{SETTLE_TIMEOUT, TestDsl, spin_until, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{Calls, OplogRules, OplogView, Terminals};
use golem_worker_executor::services::quota::{
    LeaseInterest, QuotaAllocation, QuotaService, UnlimitedQuotaService,
};
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    ToolDeployment, WorkerExecutorTestDependencies, start_with_overrides,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use test_r::{inherit_test_dep, test, timeout};

pub(crate) mod permission_admission;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("tool_runtime_bypass_owner")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_runtime_bypass_provider")]
    PrecompiledComponent
);

#[derive(Debug, PartialEq, Eq, FromSchema)]
struct NestedEvidence {
    label: String,
    ordinal: u64,
}

#[derive(Debug, PartialEq, Eq, FromSchema)]
struct ChainEvidence {
    claimed_principal: String,
    actual_principal: String,
    owner_config: String,
    owner_secret: String,
    nested: NestedEvidence,
}

#[derive(Debug, PartialEq, Eq, FromSchema)]
struct ValidationEvidence {
    label: String,
    ordinal: u64,
    stdout: Vec<u8>,
}

const MIDDLEWARE_WASM: &str = "golem_it_tool_runtime_bypass_middleware_release";
const MIDDLEWARE_COMPONENT_NAME: &str = "golem-it:tool-runtime-bypass-middleware";
const ENTITY_INVOKE: &str = "golem::entity::invoke";

/// One `QuotaService::acquire` call.
#[derive(Debug, Clone)]
struct QuotaAcquisition {
    environment_id: EnvironmentId,
    resource: ResourceName,
    amount: u64,
}

#[derive(Default)]
struct RecordingQuotaService {
    acquisitions: Mutex<Vec<QuotaAcquisition>>,
}

impl RecordingQuotaService {
    fn acquisitions(&self) -> Vec<QuotaAcquisition> {
        self.acquisitions.lock().unwrap().clone()
    }
}

#[async_trait]
impl QuotaService for RecordingQuotaService {
    async fn acquire(
        &self,
        environment_id: EnvironmentId,
        resource_name: ResourceName,
        expected_use: u64,
        previous_credit: i64,
        previous_credit_at: Option<jiff::Timestamp>,
    ) -> LeaseInterest {
        self.acquisitions.lock().unwrap().push(QuotaAcquisition {
            environment_id,
            resource: resource_name.clone(),
            amount: expected_use,
        });
        UnlimitedQuotaService
            .acquire(
                environment_id,
                resource_name,
                expected_use,
                previous_credit,
                previous_credit_at,
            )
            .await
    }

    async fn reserve_grant(&self, interest: LeaseInterest, amount: u64) -> QuotaAllocation {
        UnlimitedQuotaService.reserve_grant(interest, amount).await
    }

    async fn prepare_commit(
        &self,
        interest: LeaseInterest,
        reservation: Reservation,
        used: u64,
    ) -> golem_worker_executor::services::quota::QuotaSettlement {
        UnlimitedQuotaService
            .prepare_commit(interest, reservation, used)
            .await
    }
}

struct Fixture {
    executor: TestWorkerExecutor,
    owner_component: ComponentDto,
    owner_id: OwnedAgentId,
    other_owner_id: OwnedAgentId,
    cross_environment_owner_id: OwnedAgentId,
    account_id: AccountId,
    environment_id: EnvironmentId,
    other_environment_id: EnvironmentId,
    fingerprint: AgentFingerprint,
    other_fingerprint: AgentFingerprint,
    cross_environment_fingerprint: AgentFingerprint,
    definitions: BTreeMap<ToolName, Tool>,
    effects: Arc<Mutex<Vec<String>>>,
    quota: Arc<RecordingQuotaService>,
    _effect_server: LocalHttpServer,
}

/// The HTTP server that records the leaf effects of the provider and middleware tools.
struct EffectServer {
    port: u16,
    server: LocalHttpServer,
    effects: Arc<Mutex<Vec<String>>>,
}

/// The stored middleware component with the extracted metadata of the provider and of the
/// middleware.
struct MiddlewareChain {
    component: ComponentDto,
    provider_metadata: ExtractedComponentMetadata,
    middleware_metadata: ExtractedComponentMetadata,
}

/// Stores the middleware component in the publisher environment, then extracts the metadata of
/// `provider` and of the middleware.
async fn store_middleware_chain(
    executor: &TestWorkerExecutor,
    deps: &WorkerExecutorTestDependencies,
    publisher_environment_id: &EnvironmentId,
    provider: &PrecompiledComponent,
) -> anyhow::Result<MiddlewareChain> {
    let component = executor
        .component(publisher_environment_id, MIDDLEWARE_WASM)
        .name(MIDDLEWARE_COMPONENT_NAME)
        .store()
        .await?;
    let provider_metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", provider.wasm_name)),
        false,
        true,
    )
    .await?;
    let middleware_metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{MIDDLEWARE_WASM}.wasm")),
        false,
        true,
    )
    .await?;
    Ok(MiddlewareChain {
        component,
        provider_metadata,
        middleware_metadata,
    })
}

async fn fixture(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    owner: &PrecompiledComponent,
    provider: &PrecompiledComponent,
) -> anyhow::Result<Fixture> {
    let context = TestContext::new(last_unique_id);
    let publisher_environment_id = EnvironmentId::new();
    let other_environment_id = EnvironmentId::new();
    let environment = Arc::new(TestEnvironmentStateService::default());
    let quota = Arc::new(RecordingQuotaService::default());
    let EffectServer {
        port: effect_port,
        server: effect_server,
        effects,
    } = start_effect_server().await?;
    for (environment_id, value) in [
        (publisher_environment_id, "publisher-secret"),
        (context.default_environment_id, "caller-one-secret"),
        (other_environment_id, "caller-two-secret"),
    ] {
        environment.set_agent_secret(AgentSecret {
            id: AgentSecretId::new(),
            owner: AgentSecretOwner::Environment,
            destinations: vec![],
            environment_id,
            path: CanonicalAgentSecretPath(vec!["contextSecret".to_string()]),
            revision: AgentSecretRevision::INITIAL,
            secret_type: SchemaGraph::anonymous(SchemaType::string()),
            secret_value: Some(SchemaValue::String(value.to_string())),
        });
    }
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment.clone()),
            quota_service: Some(quota.clone()),
            ..Default::default()
        },
    )
    .await?;
    let provider_component = executor
        .component_dep(&publisher_environment_id, provider)
        .store()
        .await?;
    let owner_component = executor
        .component_dep(&context.default_environment_id, owner)
        .store()
        .await?;
    let other_owner_component = executor
        .component_dep(&other_environment_id, owner)
        .store()
        .await?;
    let MiddlewareChain {
        component: middleware_component,
        provider_metadata,
        middleware_metadata,
    } = store_middleware_chain(&executor, deps, &publisher_environment_id, provider).await?;
    let definitions = provider_metadata
        .tools
        .iter()
        .map(|definition| {
            let name = definition.commands.nodes[0].name.clone();
            (ToolName::try_from(name).unwrap(), definition.clone())
        })
        .collect::<BTreeMap<_, _>>();
    let agent_type = AgentTypeName("ToolRuntimeBypassOwner".to_string());
    for (environment_id, component) in [
        (context.default_environment_id, &owner_component),
        (other_environment_id, &other_owner_component),
    ] {
        let mut deployment = deployment_state(
            context.account_id,
            &provider_component,
            provider_metadata.tools.clone(),
        );
        install_chain(
            &mut deployment,
            &agent_type,
            &ToolName::try_from("chain-probe").unwrap(),
            middleware_component.id,
            middleware_component.revision,
            &middleware_metadata.tool_middlewares,
            &[
                "runtime-bypass-u1",
                "runtime-bypass-u2",
                "runtime-bypass-p1",
                "runtime-bypass-p2",
            ],
        );
        install_chain(
            &mut deployment,
            &agent_type,
            &ToolName::try_from("validation-probe").unwrap(),
            middleware_component.id,
            middleware_component.revision,
            &middleware_metadata.tool_middlewares,
            &["runtime-bypass-u2"],
        );
        environment.set_tool_deployment(
            environment_id,
            component.id,
            component.revision,
            Some(deployment),
        );
    }
    let agent_id = agent_key!("ToolRuntimeBypassOwner", "e2-owner");
    let owner_id = executor
        .start_agent_with(
            &owner_component.id,
            agent_id,
            HashMap::from([
                ("OWNER_MARKER".to_string(), "caller-one-config".to_string()),
                ("EFFECT_PORT".to_string(), effect_port.to_string()),
            ]),
            Vec::new(),
        )
        .await?;
    let fingerprint = executor.get_worker_metadata(&owner_id).await?.fingerprint;
    let other_owner_id = executor
        .start_agent_with(
            &owner_component.id,
            agent_key!("ToolRuntimeBypassOwner", "e2-other"),
            HashMap::from([
                ("OWNER_MARKER".to_string(), "caller-one-config".to_string()),
                ("EFFECT_PORT".to_string(), effect_port.to_string()),
            ]),
            Vec::new(),
        )
        .await?;
    let other_fingerprint = executor
        .get_worker_metadata(&other_owner_id)
        .await?
        .fingerprint;
    let cross_environment_owner_id = executor
        .start_agent_with(
            &other_owner_component.id,
            agent_key!("ToolRuntimeBypassOwner", "e2-cross-environment"),
            HashMap::from([
                ("OWNER_MARKER".to_string(), "caller-two-config".to_string()),
                ("EFFECT_PORT".to_string(), effect_port.to_string()),
            ]),
            Vec::new(),
        )
        .await?;
    let cross_environment_fingerprint = executor
        .get_worker_metadata(&cross_environment_owner_id)
        .await?
        .fingerprint;
    Ok(Fixture {
        executor,
        owner_component,
        owner_id,
        other_owner_id,
        cross_environment_owner_id,
        account_id: context.account_id,
        environment_id: context.default_environment_id,
        other_environment_id,
        fingerprint,
        other_fingerprint,
        cross_environment_fingerprint,
        definitions,
        effects,
        quota,
        _effect_server: effect_server,
    })
}

#[test]
#[timeout("3m")]
async fn immediate_successor_overlap_and_calling_owner_context(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_runtime_bypass_owner")] owner: &PrecompiledComponent,
    #[tagged_as("tool_runtime_bypass_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = fixture(last_unique_id, deps, owner, provider).await?;
    let normal = invoke_chain(&fixture, "forged-caller", "normal").await?;
    assert_eq!(normal.claimed_principal, "P2>P1>U2>U1>forged-caller");
    assert_eq!(normal.owner_config, "caller-one-config");
    assert_eq!(normal.owner_secret, "caller-one-secret");
    assert_eq!(
        normal.actual_principal,
        callers::account_text(fixture.account_id),
        "unexpected middleware caller: {}",
        normal.actual_principal
    );
    assert!(!normal.actual_principal.contains("forged-caller"));
    assert_eq!(normal.nested.label, "U1>U2>P1>P2>normal");

    let overlap = invoke_chain(&fixture, "spoofed", "overlap").await?;
    assert_eq!(
        overlap.nested.label,
        "U1[U2>P1>P2>overlap|U2>P1>P2>overlap]"
    );
    assert_eq!(fixture.effects.lock().unwrap().len(), 3);
    let acquisitions = fixture.quota.acquisitions();
    assert_eq!(acquisitions.len(), 3);
    assert!(acquisitions.iter().all(|acquisition| {
        acquisition.environment_id == fixture.environment_id
            && acquisition.resource.0 == "context-quota"
            && acquisition.amount == 7
    }));

    let oplog = fixture
        .executor
        .get_oplog(&fixture.owner_id, OplogIndex::INITIAL)
        .await?;
    let entity_names = oplog
        .starts_of(ENTITY_INVOKE)
        .into_iter()
        .filter_map(|entry| match &entry.attribution {
            PublicOplogEntryAttribution::Entity(entity) => {
                Some(entity.invocation.entity.name.clone())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(entity_names.windows(5).any(|names| names
        == [
            "runtime-bypass-u1",
            "runtime-bypass-u2",
            "runtime-bypass-p1",
            "runtime-bypass-p2",
            "chain-probe",
        ]));
    Ok(())
}

#[test]
#[timeout("3m")]
async fn calling_owner_context_isolated_across_environments(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_runtime_bypass_owner")] owner: &PrecompiledComponent,
    #[tagged_as("tool_runtime_bypass_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = fixture(last_unique_id, deps, owner, provider).await?;

    let first = invoke_chain(&fixture, "first-forged-caller", "first").await?;
    let second = invoke_chain_for(
        &fixture,
        &fixture.cross_environment_owner_id.agent_id,
        fixture.cross_environment_fingerprint,
        "second-forged-caller",
        "second",
    )
    .await?;
    let first_again = invoke_chain(&fixture, "first-again-forged-caller", "first-again").await?;

    for (evidence, config, secret, forged) in [
        (
            &first,
            "caller-one-config",
            "caller-one-secret",
            "first-forged-caller",
        ),
        (
            &second,
            "caller-two-config",
            "caller-two-secret",
            "second-forged-caller",
        ),
        (
            &first_again,
            "caller-one-config",
            "caller-one-secret",
            "first-again-forged-caller",
        ),
    ] {
        assert_eq!(evidence.owner_config, config);
        assert_eq!(evidence.owner_secret, secret);
        assert_eq!(
            evidence.actual_principal,
            callers::account_text(fixture.account_id)
        );
        assert!(!evidence.actual_principal.contains(forged));
    }

    let acquisitions = fixture.quota.acquisitions();
    assert_eq!(acquisitions.len(), 3);
    assert_eq!(acquisitions[0].environment_id, fixture.environment_id);
    assert_eq!(acquisitions[1].environment_id, fixture.other_environment_id);
    assert_eq!(acquisitions[2].environment_id, fixture.environment_id);
    assert!(
        acquisitions
            .iter()
            .all(|acquisition| acquisition.resource.0 == "context-quota"
                && acquisition.amount == 7)
    );
    assert_eq!(leaf_effect_count(&fixture), 3);
    Ok(())
}

#[test]
#[timeout("3m")]
async fn underlying_handle_is_revoked_after_return_and_cannot_cross_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_runtime_bypass_owner")] owner: &PrecompiledComponent,
    #[tagged_as("tool_runtime_bypass_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = Arc::new(fixture(last_unique_id, deps, owner, provider).await?);
    let stale_fixture = fixture.clone();
    let stale = tokio::spawn(async move { invoke_chain(&stale_fixture, "stale", "stale").await });
    let checkpoint = spin_until(SETTLE_TIMEOUT, "stale handle checkpoint", || async {
        Ok(fixture
            .effects
            .lock()
            .unwrap()
            .iter()
            .find_map(|effect| effect.strip_prefix("stale-ready/")?.parse::<u64>().ok())
            .ok_or_else(|| "no stale-ready effect".to_string()))
    })
    .await?;

    let fresh = invoke_chain_for(
        &fixture,
        &fixture.other_owner_id.agent_id,
        fixture.other_fingerprint,
        "fresh",
        "normal",
    )
    .await?;
    assert_eq!(fresh.nested.label, "U1>U2>P1>P2>normal");
    assert_eq!(leaf_effect_count(&fixture), 1);

    fixture
        .executor
        .complete_promise(
            &fixture.owner_id.environment_id,
            &PromiseId {
                agent_id: fixture.owner_id.agent_id,
                fingerprint: fixture.fingerprint,
                oplog_idx: OplogIndex::from_u64(checkpoint),
            },
            Vec::new(),
        )
        .await?;
    let stale_error = within(
        SETTLE_TIMEOUT,
        "stale operation settles after rejected use",
        stale,
    )
    .await??
    .expect_err("post-return underlying handle unexpectedly remained active");
    assert!(
        stale_error
            .to_string()
            .contains("underlying-tool capability is no longer active"),
        "unexpected stale-handle failure: {stale_error}"
    );
    assert_eq!(
        leaf_effect_count(&fixture),
        1,
        "the post-return handle reached the leaf"
    );
    Ok(())
}

#[test]
#[timeout("3m")]
async fn universal_results_are_validated_and_valid_stream_transformation_survives(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_runtime_bypass_owner")] owner: &PrecompiledComponent,
    #[tagged_as("tool_runtime_bypass_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = fixture(last_unique_id, deps, owner, provider).await?;
    for mode in ["wrong-root", "wrong-nested", "wrong-error"] {
        let effects_before = fixture.effects.lock().unwrap().len();
        let result = invoke_tool(
            &fixture,
            "validation-probe",
            vec![SchemaValue::String(mode.to_string())],
        )
        .await?;
        let AgentInvocationResult::ExternalTool { result: Err(error) } = result else {
            anyhow::bail!("{mode} unexpectedly succeeded: {result:?}");
        };
        assert!(
            matches!(
                error,
                SerializableToolRpcError::RemoteToolError(ref inner)
                    if matches!(inner.as_ref(), SerializableToolError::InvalidResult(_))
            ),
            "{mode} did not produce invalid-result: {error:?}"
        );
        assert_eq!(
            fixture.effects.lock().unwrap().len(),
            effects_before + 1,
            "{mode} repeated or skipped its independently observed leaf effect"
        );
        assert_entity_cleanup(&fixture).await;
    }

    let agent_id = agent_key!("ToolRuntimeBypassOwner", "e2-owner");
    let valid: ValidationEvidence = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.owner_component,
            &agent_id,
            "valid_transformation",
            crate::raw_params([]),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        valid,
        ValidationEvidence {
            label: "valid>valid-transform".to_string(),
            ordinal: 117,
            stdout: b"leaf-stream:valid-transform".to_vec(),
        }
    );
    assert_eq!(fixture.effects.lock().unwrap().len(), 4);
    assert_entity_cleanup(&fixture).await;

    let oplog = fixture
        .executor
        .get_oplog(&fixture.owner_id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .calls(Calls::named(ENTITY_INVOKE))
        .each_has(Terminals::exactly(1))
        .check();
    Ok(())
}

async fn invoke_chain(
    fixture: &Fixture,
    claimed: &str,
    mode: &str,
) -> anyhow::Result<ChainEvidence> {
    invoke_chain_for(
        fixture,
        &fixture.owner_id.agent_id,
        fixture.fingerprint,
        claimed,
        mode,
    )
    .await
}

async fn invoke_chain_for(
    fixture: &Fixture,
    owner_id: &AgentId,
    fingerprint: AgentFingerprint,
    claimed: &str,
    mode: &str,
) -> anyhow::Result<ChainEvidence> {
    let result = invoke_tool_for(
        fixture,
        owner_id,
        fingerprint,
        "chain-probe",
        vec![
            SchemaValue::String(claimed.to_string()),
            SchemaValue::String(mode.to_string()),
            SchemaValue::String("payload-caller".to_string()),
        ],
    )
    .await?;
    let AgentInvocationResult::ExternalTool { result: Ok(result) } = result else {
        anyhow::bail!("chain probe failed: {result:?}");
    };
    let value = result.result.expect("chain probe result");
    ChainEvidence::from_value(value.value()).map_err(anyhow::Error::msg)
}

fn leaf_effect_count(fixture: &Fixture) -> usize {
    fixture
        .effects
        .lock()
        .unwrap()
        .iter()
        .filter(|effect| effect.starts_with("chain/"))
        .count()
}

async fn assert_entity_cleanup(fixture: &Fixture) {
    let owner = OwnedAgentId::new(fixture.environment_id, &fixture.owner_id.agent_id);
    if let Some(active) = fixture.executor.active_entity_metadata(&owner).await {
        assert!(
            active.tool_operations.operations.is_empty(),
            "tool operations leaked after result settlement: {active:#?}"
        );
        assert!(
            active.slots.iter().all(|slot| slot.invocations.is_empty()),
            "entity invocations leaked after result settlement: {active:#?}"
        );
        assert!(
            active.lane.active_invocation_count == 0,
            "owner lane remained occupied after result settlement: {active:#?}"
        );
    }
}

async fn invoke_tool(
    fixture: &Fixture,
    name: &str,
    fields: Vec<SchemaValue>,
) -> anyhow::Result<AgentInvocationResult> {
    invoke_tool_for(
        fixture,
        &fixture.owner_id.agent_id,
        fixture.fingerprint,
        name,
        fields,
    )
    .await
}

async fn invoke_tool_for(
    fixture: &Fixture,
    owner_id: &AgentId,
    fingerprint: AgentFingerprint,
    name: &str,
    fields: Vec<SchemaValue>,
) -> anyhow::Result<AgentInvocationResult> {
    let command_path = vec![match name {
        "chain-probe" => "inspect".to_string(),
        "validation-probe" => "validate".to_string(),
        _ => unreachable!(),
    }];
    let name = ToolName::try_from(name).unwrap();
    let definition = &fixture.definitions[&name];
    let command = definition
        .command_index_by_path(&command_path)
        .ok_or_else(|| anyhow::anyhow!("tool `{name}` has no inspect command"))?;
    let schema = definition.canonical_input_record_schema(command)?;
    let environment_id = if owner_id == &fixture.cross_environment_owner_id.agent_id {
        fixture.other_environment_id
    } else {
        fixture.environment_id
    };
    let output = fixture
        .executor
        .invoke_external_tool_in_environment(
            environment_id,
            owner_id,
            fingerprint,
            IdempotencyKey::fresh(),
            name,
            command_path,
            TypedSchemaValue::new(schema, SchemaValue::Record { fields }),
            InvocationContextStack::fresh(),
            callers::account(fixture.account_id),
            None,
        )
        .await?;
    Ok(output.result)
}

async fn start_effect_server() -> anyhow::Result<EffectServer> {
    let effects = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/{*path}", post(record_effect))
        .with_state(effects.clone());
    let server = LocalHttpServer::serve(app).await?;
    let port = server.port();
    Ok(EffectServer {
        port,
        server,
        effects,
    })
}

async fn record_effect(
    State(effects): State<Arc<Mutex<Vec<String>>>>,
    Path(path): Path<String>,
) -> StatusCode {
    effects.lock().unwrap().push(path);
    StatusCode::NO_CONTENT
}

/// The provider's tools, bound to `ToolRuntimeBypassOwner`, with the publisher's provision env and
/// read access to every config key.
fn deployment_state(
    account_id: AccountId,
    provider: &ComponentDto,
    definitions: Vec<Tool>,
) -> ToolDeploymentState {
    ToolDeployment::new(account_id, provider)
        .account_email("e2@golem")
        .tools(definitions)
        .bound_to("ToolRuntimeBypassOwner")
        .provision_env([("OWNER_MARKER", "publisher-config"), ("EFFECT_PORT", "1")])
        .config_keys_readable(ConfigKeyScope::All)
        .build()
}

fn install_chain(
    deployment: &mut ToolDeploymentState,
    agent_type: &AgentTypeName,
    tool_name: &ToolName,
    middleware_id: ComponentId,
    middleware_revision: ComponentRevision,
    definitions: &[ToolMiddleware],
    names: &[&str],
) {
    let email = AccountEmail::new("middleware@golem");
    let account_id = deployment.registered_tools[tool_name]
        .registration
        .owner_account_id;
    let registrations = definitions
        .iter()
        .map(|definition| {
            let name = ToolMiddlewareName::try_from(definition.name.as_str()).unwrap();
            (
                name,
                RegisteredToolMiddleware {
                    deployment_revision: deployment.deployment_revision,
                    release_id: None,
                    definition: definition.clone(),
                    provision: ToolProvisionConfig::default(),
                    source: ToolMiddlewareSource::Component {
                        component_id: middleware_id,
                        component_revision: middleware_revision,
                        component_name: ComponentName(MIDDLEWARE_COMPONENT_NAME.to_string()),
                    },
                    owner_account_id: account_id,
                    owner_account_email: email.clone(),
                    metadata_version: "0.1.0".to_string(),
                    metadata_digest: Default::default(),
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut effective = deployment.registered_tools[tool_name]
        .registration
        .definition
        .clone();
    let mut occurrences = names
        .iter()
        .rev()
        .map(|name| {
            let name = ToolMiddlewareName::try_from(*name).unwrap();
            let middleware = registrations[&name].clone();
            let (expected_definition, presented_definition) = match &middleware.definition.scope {
                ToolMiddlewareScope::Universal => (None, None),
                ToolMiddlewareScope::Monomorphic(scope) => {
                    (scope.expected.clone(), Some(scope.presented.clone()))
                }
            };
            let next_effective_definition = effective.clone();
            let compatibility = expected_definition.as_ref().map(|expected| {
                compile_tool_compatibility(
                    expected,
                    &next_effective_definition,
                    ToolCompatibilityMode::StructuralSubtype,
                )
                .expect("E2 middleware compatibility")
            });
            if let Some(presented) = &presented_definition {
                effective = presented.clone();
            }
            CompiledToolMiddlewareOccurrence {
                parameters: TypedSchemaValue::new(
                    middleware.definition.parameter_schema.clone(),
                    SchemaValue::Record { fields: Vec::new() },
                ),
                middleware,
                provision: ToolProvisionConfig::default(),
                config_keys_readable: ConfigKeyScope::All,
                secret_keys_readable: SecretKeyScope::All,
                secret_keys_revealable: SecretKeyScope::All,
                filesystem_access: ToolFilesystemAccess::Unset,
                expected_definition,
                presented_definition,
                next_effective_definition,
                compatibility,
            }
        })
        .collect::<Vec<_>>();
    occurrences.reverse();
    deployment.registered_tool_middlewares.extend(registrations);
    let owner = ToolBindingOwner::AgentType {
        agent_type_name: agent_type.clone(),
    };
    deployment
        .tool_middleware_chains
        .entry(owner.clone())
        .or_default()
        .insert(
            tool_name.clone(),
            CompiledToolMiddlewareChain {
                deployment_revision: deployment.deployment_revision,
                owner,
                tool_name: tool_name.clone(),
                effective_definition: effective,
                occurrences,
            },
        );
}
