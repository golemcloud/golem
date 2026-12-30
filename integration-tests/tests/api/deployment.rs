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

use golem_client::api::{
    RegistryServiceClient, RegistryServiceClientLive, RegistryServiceDeleteComponentError,
    RegistryServiceDeployEnvironmentError, RegistryServiceGetToolReleaseError,
    RegistryServiceRollbackEnvironmentError,
};
use golem_client::model::AgentSecretCreation;
use golem_client::model::DeploymentCreation;
use golem_common::base_model::api::error_code;
use golem_common::model::Timestamp;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::{AgentTypeName, ParsedAgentKey};
use golem_common::model::agent_secret::{AgentSecretPath, CanonicalAgentSecretPath};
use golem_common::model::card::recipient::RecipientPattern;
use golem_common::model::component::{
    AgentTypeInitialPermissions, AgentTypeProvisionConfigUpdate, ComponentCreation, ComponentDto,
    ComponentName, ComponentUpdate, InstalledPlugin, PluginInstallationId, PluginPriority,
    ToolDeploymentConfigCreation, ToolDeploymentConfigUpdate, ToolProvisionConfigCreation,
};
use golem_common::model::deploy_validation_warning::DeployValidationWarning;
use golem_common::model::deployment::{
    CurrentDeployment, CurrentDeploymentRevision, DeploymentAgentSecretDefault, DeploymentPlan,
    DeploymentRevision, DeploymentRollback, DeploymentVersion,
};
use golem_common::model::diff::Hash;
use golem_common::model::domain_registration::{Domain, DomainRegistrationCreation};
use golem_common::model::environment::{Environment, EnvironmentCurrentDeploymentView};
use golem_common::model::environment_plugin_grant::{
    EnvironmentPluginGrantId, EnvironmentPluginGrantWithDetails,
};
use golem_common::model::environment_tool_grant::{
    EnvironmentToolGrantCreation, EnvironmentToolGrantDeletion, EnvironmentToolGrantWithDetails,
};
use golem_common::model::environment_tool_middleware_grant::{
    EnvironmentToolMiddlewareGrantCreation, EnvironmentToolMiddlewareGrantWithDetails,
};
use golem_common::model::external_agent_secret::AgentSecretDto;
use golem_common::model::http_api_deployment::{
    HttpApiDeploymentAgentOptions, HttpApiDeploymentCreation,
};
use golem_common::model::json::NormalizedJsonValue;
use golem_common::model::oplog::{OplogIndex, PublicAgentEntityKind};
use golem_common::model::permission_share::{
    PermissionShareCreation, PermissionShareData, PermissionShareName,
};
use golem_common::model::plugin_registration::PluginSpecDto;
use golem_common::model::tool::{
    RemoteToolDeployment, SecretKeyScope, ToolBindingInput, ToolFilesystemAccess, ToolName,
    ToolProvisionConfig,
};
use golem_common::model::tool_middleware::{
    RemoteToolMiddlewareDeployment, ToolMiddlewareInstallation, ToolMiddlewareName,
};
use golem_common::model::tool_middleware_release::{
    ToolMiddlewareReleaseByCoordinates, ToolMiddlewareReleaseById, ToolMiddlewareReleaseReference,
};
use golem_common::model::tool_release::{
    ToolRelease, ToolReleaseByCoordinates, ToolReleaseById, ToolReleaseId, ToolReleaseLifecycle,
    ToolReleaseReference,
};
use golem_common::schema::tool::{
    CommandBody, CommandNode, CommandTree, Doc, Globals, Positionals, Tool,
};
use golem_common::schema::validation::is_equivalent_cross_graph;
use golem_common::schema::{
    AgentTypeSchema, ExternalSchemaValue, FromSchema, InputSchema, NamedField, SchemaGraph,
    SchemaType, SchemaValue,
};
use golem_common::{agent_key, data_value};
use golem_service_base::clients::registry::{
    GrpcRegistryService, GrpcRegistryServiceConfig, RegistryService as _,
};
use golem_service_base::grpc::client::GrpcClientConfig;
use golem_service_base::storage::blob::fs::FileSystemBlobStorage;
use golem_service_base::storage::blob::{BlobStorageLabelledApi, BlobStorageNamespace};
use golem_test_framework::config::dsl_impl::{TestUserContext, fixture_agent_secret_defaults};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{
    DeploymentBuilder, TestDsl, TestDslExtended, component_update, deployment_from_plan,
};
use golem_test_framework::oplog::OplogView;
use integration_tests::agents::lookup_keyed_agent;
use integration_tests::registry::{ManualDeployEnv, env_path, grpc_registry, share_permissions};
use integration_tests::secrets::{external, read_secret_value};
use pretty_assertions::{assert_eq, assert_matches, assert_ne};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::fs::File;

inherit_test_dep!(EnvBasedTestDependencies);

fn cross_account_tool(version: &str) -> Tool {
    Tool {
        version: version.to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![CommandNode {
                name: "search".to_string(),
                aliases: Vec::new(),
                doc: Doc::default(),
                http: None,
                globals: Globals::default(),
                subcommands: Vec::new(),
                body: Some(CommandBody {
                    prompt_hint: None,
                    resource_read: None,
                    positionals: Positionals::default(),
                    options: Vec::new(),
                    flags: Vec::new(),
                    constraints: Vec::new(),
                    stdin: None,
                    stdout: None,
                    stderr: None,
                    result: None,
                    errors: Vec::new(),
                    annotations: None,
                }),
            }],
        },
        schema: SchemaGraph::empty(),
    }
}

fn publisher_tool_config() -> ToolDeploymentConfigCreation {
    ToolDeploymentConfigCreation {
        tool: search_tool(),
        provision: ToolProvisionConfigCreation {
            config: NormalizedJsonValue::new(json!({})),
            env: BTreeMap::new(),
            plugin_installations: Vec::new(),
            files: BTreeMap::new(),
        },
        binding: Default::default(),
        initial_permissions: Default::default(),
        components: Default::default(),
        agents: Default::default(),
    }
}

fn consumer_secret_scope() -> SecretKeyScope {
    SecretKeyScope::Keys(BTreeSet::from([CanonicalAgentSecretPath(vec![
        "search".to_string(),
        "token".to_string(),
    ])]))
}

fn search_tool() -> ToolName {
    ToolName::try_from("search").unwrap()
}

/// Whether the remote `search` tool is bound to the `GolemHostApi` agent type.
#[derive(Clone, Copy)]
enum BindToHostApi {
    Yes,
    No,
}

fn search_request(
    release_id: ToolReleaseId,
    bind_to_host_api: BindToHostApi,
) -> RemoteToolDeployment {
    let agents = match bind_to_host_api {
        BindToHostApi::Yes => [AgentTypeName("GolemHostApi".to_string())].into(),
        BindToHostApi::No => BTreeSet::new(),
    };
    RemoteToolDeployment {
        name: search_tool(),
        release: ToolReleaseReference::ById(ToolReleaseById { release_id }),
        configuration: golem_common::model::tool::ToolDeclarationConfig {
            tools: Default::default(),
            provision: ToolProvisionConfig {
                config: NormalizedJsonValue::new(json!({"tenant": "consumer"})),
                env: BTreeMap::from([("LOG_LEVEL".to_string(), "debug".to_string())]),
                plugins: Vec::new(),
                files: Vec::new(),
            },
            binding: ToolBindingInput {
                parameters: NormalizedJsonValue::new(json!({"index": "consumer-documents"})),
                secret_keys_readable: consumer_secret_scope(),
                secret_keys_revealable: consumer_secret_scope(),
                ..Default::default()
            },
            initial_permissions: Default::default(),
        },
        components: Default::default(),
        agents,
    }
}

fn filesystem_tool_request(grant: &EnvironmentToolGrantWithDetails) -> RemoteToolDeployment {
    RemoteToolDeployment {
        name: grant.release.name.clone(),
        release: ToolReleaseReference::ById(ToolReleaseById {
            release_id: grant.release.id,
        }),
        configuration: golem_common::model::tool::ToolDeclarationConfig {
            tools: Default::default(),
            provision: ToolProvisionConfig::default(),
            binding: ToolBindingInput {
                filesystem_access: ToolFilesystemAccess::Allowed,
                ..Default::default()
            },
            initial_permissions: Default::default(),
        },
        components: Default::default(),
        agents: [AgentTypeName("ToolStreamingCaller".to_string())].into(),
    }
}

fn path_policy_request(
    grant: &EnvironmentToolMiddlewareGrantWithDetails,
) -> RemoteToolMiddlewareDeployment {
    RemoteToolMiddlewareDeployment {
        name: grant.release.name.clone(),
        release: ToolMiddlewareReleaseReference::ById(ToolMiddlewareReleaseById {
            release_id: grant.release.id,
        }),
        provision: ToolProvisionConfig::default(),
    }
}

/// Installs the middleware on the `ToolStreamingCaller` binding of `write-file` only.
fn selective_path_policy_bindings(
    remote_tools: &mut [RemoteToolDeployment],
    installation: ToolMiddlewareInstallation,
) {
    let index = remote_tools
        .iter()
        .position(|tool| tool.name.as_str() == "write-file")
        .unwrap();
    let binding = &mut remote_tools[index].configuration.binding;
    binding.middleware = Some(vec![installation]);
}

#[derive(Debug, FromSchema)]
struct StreamEvidence {
    output: Vec<u8>,
    chunks_read: u32,
    bytes_read: u64,
    output_closed: bool,
    completion: String,
}

/// Streams a fixed input through the `streaming` tool's echo command and checks that the
/// output comes back unchanged in three chunks.
async fn assert_echo_stream(
    user: &TestUserContext<EnvBasedTestDependencies>,
    caller: &ComponentDto,
    agent: &ParsedAgentKey,
) -> anyhow::Result<()> {
    let stream_input = vec![0, 1, 255, 2, 3, 128, 4];
    let streamed = user
        .invoke_and_await_agent(
            caller,
            agent,
            "collect",
            data_value!("echo", stream_input.clone(), 3_u32),
        )
        .await?
        .into_typed::<StreamEvidence>()?;
    assert_eq!(streamed.output, stream_input);
    assert_eq!(streamed.chunks_read, 3);
    assert_eq!(streamed.bytes_read, 7);
    assert!(!streamed.output_closed);
    assert_eq!(streamed.completion, "ok");
    Ok(())
}

fn assert_secret_type_is_string(secret_type: &SchemaGraph) {
    let expected = SchemaGraph::anonymous(SchemaType::string());
    assert!(is_equivalent_cross_graph(
        secret_type,
        &secret_type.root,
        &expected,
        &expected.root,
    ));
}

/// Sets `ENV_VAR` on the `Counter` agent type of `component`.
async fn add_counter_env_var(
    client: &RegistryServiceClientLive,
    component: &ComponentDto,
) -> anyhow::Result<ComponentDto> {
    Ok(client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                agent_type_provision_config_updates: Some(BTreeMap::from([(
                    AgentTypeName("Counter".to_string()),
                    AgentTypeProvisionConfigUpdate {
                        env: Some(BTreeMap::from_iter(vec![(
                            "ENV_VAR".to_string(),
                            "ENV_VAR_VALUE".to_string(),
                        )])),
                        ..Default::default()
                    },
                )])),
                ..component_update(component.revision)
            },
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await?)
}

struct CompiledArtifact {
    key: PathBuf,
    last_modified_at: Timestamp,
}

async fn wait_for_compiled_artifact(
    blob_storage: &FileSystemBlobStorage,
    wasm_hash: Hash,
) -> anyhow::Result<CompiledArtifact> {
    const ARTIFACT_TIMEOUT: Duration = Duration::from_secs(30);
    let blobs = blob_storage.with("packaged_wasm", "wait_for_compiled_artifact");
    let namespace = BlobStorageNamespace::CompilationCache;
    let directory = PathBuf::from(wasm_hash.to_string());
    tokio::time::timeout(ARTIFACT_TIMEOUT, async {
        loop {
            let objects = blobs.list_dir(namespace.clone(), &directory).await?;
            if !objects.is_empty() {
                assert_eq!(objects.len(), 1, "one compiled artifact per Wasm hash");
                let key = objects.into_iter().next().unwrap();
                let metadata = blobs
                    .get_metadata(namespace.clone(), &key)
                    .await?
                    .expect("the compiled artifact must exist");
                if metadata.size > 0 {
                    return Ok::<_, anyhow::Error>(CompiledArtifact {
                        key,
                        last_modified_at: metadata.last_modified_at,
                    });
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await?
}

#[test]
#[timeout("90s")]
async fn packaged_wasm_uses_one_compiled_artifact_across_environments(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, first) = user.app_and_env().await?;
    let (_, second) = user.app_and_env().await?;
    let (_, marker_env) = user.app_and_env().await?;
    // The spawned compiler uses this store, not deps.blob_storage(), which holds DSL fixtures.
    let blob_storage = FileSystemBlobStorage::attach_existing(
        &std::env::temp_dir().join("ittest-local-object-store/golem"),
    )?;

    // An empty component with a unique custom section avoids hitting an artifact from another run.
    let mut wasm = b"\0asm\x0d\0\x01\0\0\x12\x01x".to_vec();
    wasm.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    let wasm_hash = Hash::new(blake3::hash(&wasm));
    let digest = format!("sha256:{:x}", Sha256::digest(&wasm));
    let request = serde_json::from_value(json!({
        "componentName": "probe:packaged",
        "packageMetadata": {
            "source": "./fixture.tar",
            "packageDigest": digest,
            "layerDigest": digest,
        },
    }))?;

    let mut original_artifact = None;
    for environment in [&first, &second] {
        let component = client
            .create_component(&environment.id.0, &request, wasm.clone(), None::<Vec<u8>>)
            .await?;
        assert_eq!(component.wasm_hash, wasm_hash);
        let plan = client
            .get_environment_deployment_plan(&environment.id.0)
            .await?;
        client
            .deploy_environment(&environment.id.0, &deployment_from_plan(&plan, "0.0.1"))
            .await?;
        if environment.id == first.id {
            let artifact = wait_for_compiled_artifact(&blob_storage, wasm_hash).await?;
            // Blob metadata has millisecond precision. A later rewrite must have a new timestamp.
            while Timestamp::now_utc().to_millis() <= artifact.last_modified_at.to_millis() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            original_artifact = Some(artifact);
        }
    }

    // Compile and upload queues are FIFO. This distinct artifact is a barrier after the duplicate.
    let mut changed_wasm = wasm;
    changed_wasm[11] = b'y';
    let changed_hash = Hash::new(blake3::hash(&changed_wasm));
    assert_ne!(changed_hash, wasm_hash);
    let marker = serde_json::from_value(json!({ "componentName": "probe:marker" }))?;
    let marker_component = client
        .create_component(&marker_env.id.0, &marker, changed_wasm, None::<Vec<u8>>)
        .await?;
    assert_eq!(marker_component.wasm_hash, changed_hash);

    let marker_artifact = wait_for_compiled_artifact(&blob_storage, changed_hash).await?;
    let original_artifact = original_artifact.unwrap();
    assert_ne!(marker_artifact.key, original_artifact.key);
    assert_eq!(
        marker_artifact.key.file_name(),
        original_artifact.key.file_name(),
        "distinct Wasm uses the same engine fingerprint but a different cache key"
    );
    let blobs = blob_storage.with("packaged_wasm", "check_reuse");
    assert_eq!(
        blobs
            .list_dir(
                BlobStorageNamespace::CompilationCache,
                Path::new(&wasm_hash.to_string()),
            )
            .await?,
        vec![original_artifact.key.clone()],
        "both environments must share one compiled artifact"
    );
    let metadata = blobs
        .get_metadata(
            BlobStorageNamespace::CompilationCache,
            &original_artifact.key,
        )
        .await?
        .expect("the shared compiled artifact must still exist");
    assert_eq!(
        metadata.last_modified_at, original_artifact.last_modified_at,
        "the second environment must reuse the artifact without rewriting it"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deploy_environment(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;

    test.user
        .component(&test.env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    let plan = test.plan().await?;
    let deployment = test.deploy(&deployment_from_plan(&plan, "0.0.1")).await?;

    // plan hash and actual hash are the same
    assert_eq!(deployment.deployment_hash, plan.deployment_hash);

    // Can get hash and current revision from environment
    {
        let fetched_environment = test.client.get_environment(&test.env.id.0).await?;
        let Some(current_deployment) = fetched_environment.current_deployment else {
            panic!("expected current_deployment to be Some");
        };
        assert_eq!(current_deployment.deployment_revision, deployment.revision);
        assert_eq!(
            current_deployment.deployment_hash,
            deployment.deployment_hash
        );
    }

    // Summary of the deployed deployment is the same as the original plan
    {
        let fetched_deployment = test
            .client
            .get_deployment_summary(&test.env.id.0, deployment.revision.into())
            .await?;
        assert_eq!(fetched_deployment.deployment_hash, plan.deployment_hash);
        assert_eq!(fetched_deployment.components, plan.components);
    }

    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn deploys_newly_staged_provider_with_tool_binding(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    user.component(&env.id, "golem_it_tool_streaming_rust_caller_release")
        .name("golem-it:tool-streaming-rust-caller")
        .store()
        .await?;

    user.component(&env.id, "golem_it_tool_streaming_rust_provider_release")
        .name("golem-it:tool-streaming-rust-provider")
        .with_tool_agent_binding("streaming", "ToolStreamingCaller")?
        .store()
        .await?;

    Ok(())
}

/// The plan and the result of a deployment that asks to replace incompatible agent secrets.
struct SecretResetDeployment {
    plan: DeploymentPlan,
    result: Result<CurrentDeployment, golem_client::Error<RegistryServiceDeployEnvironmentError>>,
}

/// Deploys a new counters component and asks to replace incompatible agent secrets, in an
/// environment whose compatibility check is `compatibility_check`.
async fn deploy_with_secret_reset(
    deps: &EnvBasedTestDependencies,
    compatibility_check: bool,
) -> anyhow::Result<SecretResetDeployment> {
    let mut test = ManualDeployEnv::new(deps).await?;
    test.set_compatibility_check(compatibility_check).await?;

    test.user
        .component(&test.env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    let plan = test.plan().await?;
    let result = test
        .deploy(&DeploymentCreation {
            replace_incompatible_agent_secrets: true,
            ..deployment_from_plan(&plan, "0.0.1")
        })
        .await;

    Ok(SecretResetDeployment { plan, result })
}

#[test]
#[tracing::instrument]
async fn deploy_rejects_reset_secret_override_when_compatibility_check_enabled(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let reset = deploy_with_secret_reset(deps, true).await?;

    let Err(golem_client::Error::Item(RegistryServiceDeployEnvironmentError::Error400(body))) =
        reset.result
    else {
        panic!("expected a 400 error, got {:?}", reset.result);
    };
    assert_eq!(body.code, error_code::deployment_validation::FAILED);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deploy_allows_reset_secret_override_when_compatibility_check_disabled(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let reset = deploy_with_secret_reset(deps, false).await?;

    let deployment = reset.result?;
    assert_eq!(deployment.deployment_hash, reset.plan.deployment_hash);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn fail_with_409_on_hash_mismatch(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;

    test.user
        .component(&test.env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    {
        let result = test
            .deploy(&DeploymentCreation {
                current_revision: None,
                expected_deployment_hash: Hash::empty(),
                version: DeploymentVersion("0.0.1".to_string()),
                publish_tools: Vec::new(),
                publish_tool_middlewares: Vec::new(),
                remote_tool_middlewares: Vec::new(),
                universal_tool_middlewares: Vec::new(),
                environment_tool_middleware_bindings: Default::default(),
                agent_tool_middleware_bindings: Default::default(),
                remote_tools: Vec::new(),
                mcp_imports: Vec::new(),
                agent_secret_defaults: Vec::new(),
                quota_resource_defaults: Vec::new(),
                retry_policy_defaults: Vec::new(),
                replace_incompatible_agent_secrets: false,
            })
            .await;

        let Err(golem_client::Error::Item(RegistryServiceDeployEnvironmentError::Error409(body))) =
            result
        else {
            panic!("expected a 409 error, got {result:?}");
        };
        assert_eq!(body.code, error_code::DEPLOYMENT_HASH_MISMATCH);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn get_component_version_from_previous_deployment(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;

    let component = test
        .user
        .component(&test.env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    let plan_1 = test.plan().await?;
    let deployment_1 = test.deploy(&deployment_from_plan(&plan_1, "0.0.1")).await?;

    let updated_component = add_counter_env_var(&test.client, &component).await?;

    let plan_2 = test.plan().await?;
    let deployment_2 = test
        .deploy(&DeploymentCreation {
            current_revision: Some(deployment_1.current_revision),
            ..deployment_from_plan(&plan_2, "0.0.2")
        })
        .await?;

    {
        let fetched_component = test
            .client
            .get_deployment_component(
                &test.env.id.0,
                deployment_1.revision.into(),
                &component.component_name.0,
            )
            .await?;
        assert_eq!(fetched_component, component);
    }

    {
        let fetched_component = test
            .client
            .get_deployment_component(
                &test.env.id.0,
                deployment_2.revision.into(),
                &component.component_name.0,
            )
            .await?;
        assert_eq!(fetched_component, updated_component);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn full_deployment(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;

    // needs to be static as it's used for hash calculation
    let domain = Domain("full-deployment-test.golem.cloud".to_string());

    test.client
        .create_domain_registration(
            &test.env.id.0,
            &DomainRegistrationCreation {
                domain: domain.clone(),
            },
        )
        .await?;

    let component = test
        .user
        .component(&test.env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .store()
        .await?;

    let http_api_deployment_creation = HttpApiDeploymentCreation {
        tools: BTreeMap::new(),
        scheme: Default::default(),
        domain: domain.clone(),
        agents: BTreeMap::from_iter([(
            AgentTypeName("HttpAgent".to_string()),
            HttpApiDeploymentAgentOptions::default(),
        )]),
        webhooks_prefix: HttpApiDeploymentCreation::default_webhooks_prefix(),
        openapi_endpoint_prefix: HttpApiDeploymentCreation::default_openapi_endpoint_prefix(),
    };

    let http_api_deployment = test
        .client
        .create_http_api_deployment(&test.env.id.0, &http_api_deployment_creation)
        .await?;

    let plan = test.plan().await?;

    // Verify plan structure without comparing exact hashes
    assert_eq!(plan.current_revision, None);
    assert_eq!(plan.components.len(), 1);
    assert_eq!(
        plan.components[0].name,
        ComponentName("golem-it:agent-sdk-ts".to_string())
    );
    assert_eq!(plan.components[0].id, component.id);
    assert_eq!(plan.components[0].revision, component.revision);
    assert_eq!(plan.http_api_deployments.len(), 1);
    assert_eq!(plan.http_api_deployments[0].id, http_api_deployment.id);
    assert_eq!(
        plan.http_api_deployments[0].revision,
        http_api_deployment.revision
    );
    assert_eq!(plan.http_api_deployments[0].domain, domain);

    let mut request = deployment_from_plan(&plan, "0.0.1");
    request.agent_secret_defaults = fixture_agent_secret_defaults("golem_it_agent_sdk_ts");
    let deployment = test.deploy(&request).await?;
    assert_eq!(deployment.deployment_hash, plan.deployment_hash);

    {
        let fetched = test
            .client
            .get_deployment_summary(&test.env.id.0, deployment.revision.into())
            .await?;

        assert_eq!(fetched.deployment_hash, plan.deployment_hash);
        assert_eq!(fetched.components, plan.components);
        assert_eq!(fetched.http_api_deployments, plan.http_api_deployments);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn rollback(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let ManualDeployEnv {
        user, client, env, ..
    } = ManualDeployEnv::new(deps).await?;

    user.component(&env.id, "golem_it_agent_rpc")
        .name("golem-it:agent-rpc")
        .store()
        .await?;

    let deployment_1 = user.deploy_environment(env.id).await?;

    user.component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    let deployment_2 = user.deploy_environment(env.id).await?;

    assert_ne!(deployment_2.revision, deployment_1.revision);
    assert_ne!(deployment_2.deployment_hash, deployment_1.deployment_hash);

    // noop rollback
    {
        let result = client
            .rollback_environment(
                &env.id.0,
                &DeploymentRollback {
                    current_revision: deployment_2.current_revision,
                    deployment_revision: deployment_2.revision,
                },
            )
            .await;

        let Err(golem_client::Error::Item(RegistryServiceRollbackEnvironmentError::Error409(body))) =
            result
        else {
            panic!("expected a 409 error, got {result:?}");
        };
        assert_eq!(body.code, error_code::DEPLOYMENT_NOOP);
    }

    {
        let env = client.get_environment(&env.id.0).await?;
        assert_eq!(
            env.current_deployment,
            Some(EnvironmentCurrentDeploymentView {
                revision: deployment_2.current_revision,
                deployment_revision: deployment_2.revision,
                deployment_version: deployment_2.version,
                deployment_hash: deployment_2.deployment_hash
            })
        )
    };

    // actual rollback
    let rollback_result = client
        .rollback_environment(
            &env.id.0,
            &DeploymentRollback {
                current_revision: deployment_2.current_revision,
                deployment_revision: deployment_1.revision,
            },
        )
        .await?;

    let expected_revision = deployment_2.current_revision.next()?;

    assert_eq!(rollback_result.current_revision, expected_revision);
    assert_eq!(rollback_result.revision, deployment_1.revision);
    assert_eq!(
        rollback_result.deployment_hash,
        deployment_1.deployment_hash
    );
    assert_eq!(rollback_result.version, deployment_1.version);

    {
        let env = client.get_environment(&env.id.0).await?;
        assert_eq!(
            env.current_deployment,
            Some(EnvironmentCurrentDeploymentView {
                revision: expected_revision,
                deployment_revision: deployment_1.revision,
                deployment_version: deployment_1.version,
                deployment_hash: deployment_1.deployment_hash
            })
        )
    };

    Ok(())
}

#[test]
#[tracing::instrument]
async fn filter_deployments_by_version(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let ManualDeployEnv {
        user, client, env, ..
    } = ManualDeployEnv::new(deps).await?;

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    let deployment_1 = user.deploy_environment(env.id).await?;

    add_counter_env_var(&client, &component).await?;

    let deployment_2 = user.deploy_environment(env.id).await?;

    {
        let deployments = client.list_deployments(&env.id.0, None).await?;
        assert_eq!(
            deployments.values,
            vec![deployment_1.clone().into(), deployment_2.clone().into()]
        )
    }

    {
        let deployments = client
            .list_deployments(&env.id.0, Some(&deployment_2.version.0))
            .await?;
        assert_eq!(deployments.values, vec![deployment_2.clone().into()])
    }

    Ok(())
}

fn secret_path() -> Vec<String> {
    vec!["secret".into()]
}

/// An environment that deploys the TypeScript agent SDK component with a default for its
/// `secret` agent secret.
struct SecretDefaultTest {
    test: ManualDeployEnv,
}

impl SecretDefaultTest {
    async fn new(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        Ok(Self {
            test: ManualDeployEnv::new(deps).await?,
        })
    }

    async fn create_secret(
        &self,
        secret_type: SchemaGraph,
        secret_value: Option<ExternalSchemaValue>,
    ) -> anyhow::Result<()> {
        self.test
            .client
            .create_agent_secret(
                &self.test.env.id.0,
                &AgentSecretCreation {
                    destinations: Vec::new(),
                    path: AgentSecretPath(secret_path()),
                    secret_type,
                    secret_value,
                },
            )
            .await?;
        Ok(())
    }

    async fn store_component(&self) -> anyhow::Result<()> {
        self.test
            .user
            .component(&self.test.env.id, "golem_it_agent_sdk_ts")
            .name("golem-it:agent-sdk-ts")
            .store()
            .await?;
        Ok(())
    }

    async fn deploy_with_secret_default(
        &self,
        secret_value: serde_json::Value,
    ) -> anyhow::Result<
        Result<CurrentDeployment, golem_client::Error<RegistryServiceDeployEnvironmentError>>,
    > {
        let mut defaults = Self::other_secret_defaults();
        defaults.push(DeploymentAgentSecretDefault {
            path: AgentSecretPath(secret_path()),
            secret_value,
        });
        let plan = self.test.plan().await?;
        Ok(self
            .test
            .deploy(&DeploymentCreation {
                agent_secret_defaults: defaults,
                ..deployment_from_plan(&plan, "0.0.1")
            })
            .await)
    }

    fn other_secret_defaults() -> Vec<DeploymentAgentSecretDefault> {
        [
            (&["nested", "nestedSecret"][..], json!(42)),
            (&["complexSecret"][..], json!({"foo": "foo", "bar": 1})),
            (&["secretPath"][..], json!("test")),
        ]
        .into_iter()
        .map(|(path, secret_value)| DeploymentAgentSecretDefault {
            path: AgentSecretPath(path.iter().map(|segment| (*segment).to_string()).collect()),
            secret_value,
        })
        .collect()
    }

    /// The `secret` agent secret, after checking that the environment has the component's four
    /// secrets and that `secret` is a string.
    async fn stored_secret(&self) -> anyhow::Result<AgentSecretDto> {
        let secrets = self
            .test
            .client
            .list_environment_agent_secrets(&self.test.env.id.0)
            .await?;

        assert_eq!(secrets.values.len(), 4);
        let secret = secrets
            .values
            .into_iter()
            .find(|sec| sec.path.0 == secret_path())
            .unwrap();

        assert_eq!(secret.path.0, secret_path());
        assert_secret_type_is_string(&secret.secret_type);
        Ok(secret)
    }
}

#[test]
#[tracing::instrument]
async fn deploy_rejects_missing_required_secret_without_default(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = SecretDefaultTest::new(deps).await?;
    fixture.store_component().await?;
    let plan = fixture.test.plan().await?;
    let request = DeploymentCreation {
        agent_secret_defaults: SecretDefaultTest::other_secret_defaults(),
        ..deployment_from_plan(&plan, "0.0.1")
    };
    let result = fixture.test.deploy(&request).await;
    let Err(golem_client::Error::Item(RegistryServiceDeployEnvironmentError::Error400(body))) =
        result
    else {
        panic!("expected deployment validation error, got {result:?}");
    };
    assert_eq!(body.code, error_code::deployment_validation::FAILED);
    assert_eq!(
        body.errors,
        vec![format!(
            "{}: Required agent secret at path secret is not defined in the environment and has no deployment default",
            error_code::deployment_validation::AGENT_SECRET_REFERENCE_NOT_FOUND
        )]
    );
    assert!(
        fixture
            .test
            .client
            .list_environment_agent_secrets(&fixture.test.env.id.0)
            .await?
            .values
            .is_empty()
    );
    fixture
        .create_secret(
            SchemaGraph::anonymous(SchemaType::string()),
            Some(external(SchemaValue::String("configured".into()))),
        )
        .await?;
    fixture.test.deploy(&request).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
async fn deploy_creates_missing_secret_from_default(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = SecretDefaultTest::new(deps).await?;
    test.store_component().await?;

    test.deploy_with_secret_default(json!("foo")).await??;

    let secret = test.stored_secret().await?;
    assert!(secret.has_value);
    assert_eq!(
        read_secret_value(deps, &secret).await?,
        Some(SchemaValue::String("foo".to_string()))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deploy_ignores_default_if_secret_already_exists(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = SecretDefaultTest::new(deps).await?;
    test.create_secret(
        SchemaGraph::anonymous(SchemaType::string()),
        Some(external(SchemaValue::String("bar".to_string()))),
    )
    .await?;
    test.store_component().await?;

    test.deploy_with_secret_default(json!("foo")).await??;

    let secret = test.stored_secret().await?;
    // Existing value must be preserved
    assert!(secret.has_value);
    assert_eq!(
        read_secret_value(deps, &secret).await?,
        Some(SchemaValue::String("bar".to_string()))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deploy_uses_default_if_secret_already_exists_with_no_value(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = SecretDefaultTest::new(deps).await?;
    test.create_secret(SchemaGraph::anonymous(SchemaType::string()), None)
        .await?;
    test.store_component().await?;

    test.deploy_with_secret_default(json!("foo")).await??;

    let secret = test.stored_secret().await?;
    assert!(secret.has_value);
    assert_eq!(
        read_secret_value(deps, &secret).await?,
        Some(SchemaValue::String("foo".to_string()))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deploy_fails_if_existing_secret_type_mismatches_default(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = SecretDefaultTest::new(deps).await?;
    test.create_secret(
        SchemaGraph::anonymous(SchemaType::bool()),
        Some(external(SchemaValue::Bool(false))),
    )
    .await?;
    test.store_component().await?;

    let result = test.deploy_with_secret_default(json!("abc")).await?;

    let Err(golem_client::Error::Item(RegistryServiceDeployEnvironmentError::Error400(body))) =
        result
    else {
        panic!("expected a 400 error, got {result:?}");
    };
    assert_eq!(body.code, error_code::deployment_validation::FAILED);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deploy_fails_if_secret_default_mismatches_component(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = SecretDefaultTest::new(deps).await?;
    test.store_component().await?;

    let result = test.deploy_with_secret_default(json!(false)).await?;

    let Err(golem_client::Error::Item(RegistryServiceDeployEnvironmentError::Error400(body))) =
        result
    else {
        panic!("expected a 400 error, got {result:?}");
    };
    assert_eq!(body.code, error_code::deployment_validation::FAILED);

    Ok(())
}

/// The account that publishes the `search` tool from its component.
struct Publisher {
    test: ManualDeployEnv,
    component: ComponentDto,
}

impl Publisher {
    async fn new(deps: &EnvBasedTestDependencies, test: ManualDeployEnv) -> anyhow::Result<Self> {
        let component = test
            .client
            .create_component(
                &test.env.id.0,
                &ComponentCreation {
                    package_metadata: None,
                    component_name: ComponentName::try_from("publisher-tools:search")
                        .map_err(anyhow::Error::msg)?,
                    component_provision_config: Default::default(),
                    agent_types: Vec::new(),
                    oplog_processor_config: None,
                    agent_type_provision_configs: BTreeMap::new(),
                    tools: vec![cross_account_tool("1.2.0")],
                    tool_middlewares: Vec::new(),
                    tool_middleware_provision_configs: BTreeMap::new(),
                    tool_deployment_configs: BTreeMap::from([(
                        search_tool(),
                        publisher_tool_config(),
                    )]),
                },
                File::open(
                    deps.component_directory()
                        .join("it_agent_counters_release.wasm"),
                )
                .await?,
                None::<File>,
            )
            .await?;
        Ok(Self { test, component })
    }

    /// Deploys the environment with the `search` tool published and returns the release of
    /// `search` at `version` that the deployment creates.
    async fn publish_search(&self, version: &str) -> anyhow::Result<ToolRelease> {
        let plan = self.test.plan().await?;
        let built = DeploymentBuilder::from_plan(&plan, &format!("publisher-{version}"))
            .publish_tool(&search_tool())
            .build()?;
        self.test.deploy(&built).await?;

        Ok(self
            .test
            .client
            .list_account_tool_releases(&self.test.user.account_id.0)
            .await?
            .values
            .into_iter()
            .find(|release| release.name == search_tool() && release.version == version)
            .unwrap_or_else(|| panic!("publisher deployment must create search@{version}")))
    }
}

/// The account that deploys the published `search` tool as a remote tool, with a second
/// environment in the same application that holds no grant.
struct Consumer {
    test: ManualDeployEnv,
    other_env: Environment,
}

/// A consumer deployment of the remote `search` tool, with the hash of the remote tool that
/// the deployment requested.
struct RemoteSearchDeployment {
    deployment: CurrentDeployment,
    hash: Hash,
}

impl Consumer {
    async fn new(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let test = ManualDeployEnv::new(deps).await?;
        let other_env = test.user.env(&test.env.application_id).await?;
        Ok(Self { test, other_env })
    }

    async fn deploy_search(
        &self,
        grant: &EnvironmentToolGrantWithDetails,
        release_id: ToolReleaseId,
        version: &str,
    ) -> anyhow::Result<RemoteSearchDeployment> {
        let plan = self.test.plan().await?;
        let builder = DeploymentBuilder::from_plan(&plan, version)
            .remote_tool(grant, search_request(release_id, BindToHostApi::Yes));
        let hash = builder.remote_tool_hash(&search_tool())?;
        let built = builder.build()?;

        let deployment = self.test.deploy(&built).await?;
        Ok(RemoteSearchDeployment { deployment, hash })
    }

    /// Checks that the deployment at `revision` holds one remote tool, of hash `hash`.
    async fn assert_search_deployed(
        &self,
        revision: DeploymentRevision,
        hash: Hash,
    ) -> anyhow::Result<()> {
        let summary = self
            .test
            .client
            .get_deployment_summary(&self.test.env.id.0, revision.into())
            .await?;
        assert_eq!(summary.remote_tools.len(), 1);
        assert_eq!(summary.remote_tools[0].hash, hash);
        Ok(())
    }
}

/// Starts the `GolemHostApi` agent `agent_name` and checks that its call of the remote
/// `search` tool reaches the component dispatch: the call fails because the component has no
/// such command, not because the tool is denied or missing.
async fn assert_reaches_dispatch(
    consumer: &Consumer,
    component: &ComponentDto,
    agent_name: &str,
    why: &str,
) -> anyhow::Result<()> {
    let user = &consumer.test.user;
    let tool_name = search_tool();
    let agent = agent_key!("GolemHostApi", agent_name);
    user.start_agent(&component.id, agent.clone()).await?;
    let result = user
        .invoke_and_await_agent(
            component,
            &agent,
            "tool_rpc_invoke_and_await_result",
            data_value!(tool_name.as_str(), Vec::<String>::new(), String::new()),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        result.as_ref().is_err_and(|error| {
            error.contains("RemoteToolError")
                && error.contains("InvalidToolName")
                && error.contains(tool_name.as_str())
                && !error.contains("Denied")
                && !error.contains("NotFound")
        }),
        "{why}: {result:?}"
    );
    Ok(())
}

async fn check_release_privacy(
    publisher: &Publisher,
    consumer: &Consumer,
    release_v12: &ToolRelease,
) -> anyhow::Result<()> {
    let published_source_deletion = publisher
        .test
        .client
        .delete_component(
            &publisher.component.id.0,
            publisher.component.revision.into(),
        )
        .await;
    let Err(golem_client::Error::Item(RegistryServiceDeleteComponentError::Error409(body))) =
        published_source_deletion
    else {
        panic!(
            "a component revision referenced by a tool release and deployment snapshot must not be deleted: {published_source_deletion:?}"
        );
    };
    assert_eq!(body.code, error_code::COMPONENT_IN_USE);

    let release_lookup = consumer
        .test
        .client
        .get_tool_release(&release_v12.id.0)
        .await;
    let Err(golem_client::Error::Item(RegistryServiceGetToolReleaseError::Error404(body))) =
        release_lookup
    else {
        panic!("expected a 404 error, got {release_lookup:?}");
    };
    assert_eq!(body.code, error_code::TOOL_RELEASE_NOT_FOUND);

    Ok(())
}

async fn grant_v12(
    publisher: &Publisher,
    consumer: &Consumer,
    release_v12: &ToolRelease,
) -> anyhow::Result<EnvironmentToolGrantWithDetails> {
    let grant_v12 = consumer
        .test
        .client
        .create_environment_tool_grant(
            &consumer.test.env.id.0,
            &EnvironmentToolGrantCreation {
                release: ToolReleaseReference::ByCoordinates(ToolReleaseByCoordinates {
                    account: publisher.test.user.account_email.clone(),
                    name: search_tool(),
                    version: "1.2.0".to_string(),
                }),
                automatic: false,
            },
        )
        .await?;

    assert_eq!(grant_v12.release.id, release_v12.id);
    assert!(
        consumer
            .test
            .client
            .list_environment_tool_grants(&consumer.other_env.id.0)
            .await?
            .values
            .is_empty(),
        "a grant must not leak to another environment in the same account"
    );

    Ok(grant_v12)
}

async fn check_ungranted_environment_rejects(
    consumer: &Consumer,
    grant_v12: &EnvironmentToolGrantWithDetails,
    release_v12: &ToolRelease,
) -> anyhow::Result<()> {
    let other_plan = consumer
        .test
        .client
        .get_environment_deployment_plan(&consumer.other_env.id.0)
        .await?;
    let built = DeploymentBuilder::from_plan(&other_plan, "ungranted")
        .remote_tool(grant_v12, search_request(release_v12.id, BindToHostApi::No))
        .build()?;

    let ungranted_deploy = consumer
        .test
        .client
        .deploy_environment(&consumer.other_env.id.0, &built)
        .await;

    let Err(golem_client::Error::Item(RegistryServiceDeployEnvironmentError::Error400(body))) =
        ungranted_deploy
    else {
        panic!("expected a 400 error, got {ungranted_deploy:?}");
    };
    assert_eq!(body.code, error_code::deployment_validation::FAILED);

    Ok(())
}

/// The consumer's host API component and its deployment of the remote `search@1.2.0`.
struct ConsumerV12 {
    component: ComponentDto,
    search: RemoteSearchDeployment,
}

async fn deploy_consumer_v12(
    consumer: &Consumer,
    grant_v12: &EnvironmentToolGrantWithDetails,
    release_v12: &ToolRelease,
) -> anyhow::Result<ConsumerV12> {
    let component = consumer
        .test
        .user
        .component(&consumer.test.env.id, "golem_it_host_api_tests_release")
        .name("consumer-tools:host-api")
        .unique()
        .store()
        .await?;
    let search = consumer
        .deploy_search(grant_v12, release_v12.id, "consumer-1.2.0")
        .await?;

    consumer
        .assert_search_deployed(search.deployment.revision, search.hash)
        .await?;
    assert_reaches_dispatch(
        consumer,
        &component,
        "remote-search-1-2",
        "a granted remote release must reach the admitted component dispatch boundary",
    )
    .await?;

    Ok(ConsumerV12 { component, search })
}

async fn publish_v13(publisher: &Publisher) -> anyhow::Result<ToolRelease> {
    let publisher_component_v13 = publisher
        .test
        .client
        .update_component(
            &publisher.component.id.0,
            &ComponentUpdate {
                tools: Some(vec![cross_account_tool("1.3.0")]),
                tool_deployment_config_updates: Some(BTreeMap::from([(
                    search_tool(),
                    ToolDeploymentConfigUpdate {
                        tool: None,
                        provision: None,
                        binding: None,
                        initial_permissions: None,
                        components: None,
                        agents: None,
                    },
                )])),
                ..component_update(publisher.component.revision)
            },
            None::<File>,
            None::<File>,
        )
        .await?;
    assert_ne!(
        publisher_component_v13.revision,
        publisher.component.revision
    );

    publisher.publish_search("1.3.0").await
}

async fn check_consumer_pinned_to_v12(
    consumer: &Consumer,
    consumer_v12: &ConsumerV12,
) -> anyhow::Result<()> {
    let current_consumer_environment = consumer
        .test
        .client
        .get_environment(&consumer.test.env.id.0)
        .await?;
    let current_consumer_deployment = current_consumer_environment
        .current_deployment
        .expect("consumer environment must retain its current deployment");

    assert_eq!(
        current_consumer_deployment.deployment_revision,
        consumer_v12.search.deployment.revision
    );
    consumer
        .assert_search_deployed(
            current_consumer_deployment.deployment_revision,
            consumer_v12.search.hash,
        )
        .await
}

async fn deploy_consumer_v13(
    consumer: &Consumer,
    release_v13: &ToolRelease,
    consumer_v12: &ConsumerV12,
) -> anyhow::Result<EnvironmentToolGrantWithDetails> {
    let grant_v13 = consumer
        .test
        .client
        .create_environment_tool_grant(
            &consumer.test.env.id.0,
            &EnvironmentToolGrantCreation {
                release: ToolReleaseReference::ById(ToolReleaseById {
                    release_id: release_v13.id,
                }),
                automatic: false,
            },
        )
        .await?;
    let search_v13 = consumer
        .deploy_search(&grant_v13, release_v13.id, "consumer-1.3.0")
        .await?;

    consumer
        .assert_search_deployed(search_v13.deployment.revision, search_v13.hash)
        .await?;
    assert_ne!(search_v13.hash, consumer_v12.search.hash);

    Ok(grant_v13)
}

async fn check_revocation_keeps_snapshot(
    consumer: &Consumer,
    consumer_v12: &ConsumerV12,
    grant_v13: &EnvironmentToolGrantWithDetails,
) -> anyhow::Result<()> {
    consumer
        .test
        .client
        .delete_environment_tool_grant(
            &grant_v13.grant.id.0,
            &EnvironmentToolGrantDeletion { automatic: false },
        )
        .await?;

    assert_reaches_dispatch(
        consumer,
        &consumer_v12.component,
        "remote-search-revoked",
        "grant revocation must not invalidate the current deployment snapshot",
    )
    .await
}

async fn check_depublication_keeps_snapshot(
    publisher: &Publisher,
    consumer: &Consumer,
    consumer_v12: &ConsumerV12,
    grant_v13: &EnvironmentToolGrantWithDetails,
    release_v12: &ToolRelease,
    release_v13: &ToolRelease,
) -> anyhow::Result<()> {
    consumer
        .test
        .client
        .restore_environment_tool_grant(&grant_v13.grant.id.0)
        .await?;
    let de_published = publisher
        .test
        .client
        .de_publish_tool_release(&release_v13.id.0)
        .await?;

    // De-publication hides the grant of the de-published release
    assert_eq!(de_published.lifecycle, ToolReleaseLifecycle::DePublished);
    let grants_after_depublication = consumer
        .test
        .client
        .list_environment_tool_grants(&consumer.test.env.id.0)
        .await?
        .values;
    assert_eq!(grants_after_depublication.len(), 1);
    assert_eq!(grants_after_depublication[0].release.id, release_v12.id);

    assert_reaches_dispatch(
        consumer,
        &consumer_v12.component,
        "remote-search-de-published",
        "de-publication must not invalidate the current deployment snapshot",
    )
    .await
}

async fn check_restore_reactivates_grants(
    publisher: &Publisher,
    consumer: &Consumer,
    release_v12: &ToolRelease,
    release_v13: &ToolRelease,
) -> anyhow::Result<()> {
    let restored_release = publisher
        .test
        .client
        .restore_tool_release(&release_v13.id.0)
        .await?;

    assert_eq!(restored_release.lifecycle, ToolReleaseLifecycle::Published);
    let grants_after_release_restore = consumer
        .test
        .client
        .list_environment_tool_grants(&consumer.test.env.id.0)
        .await?
        .values;
    assert_eq!(grants_after_release_restore.len(), 2);
    assert!(
        grants_after_release_restore
            .iter()
            .any(|grant| grant.release.id == release_v12.id)
    );
    assert!(
        grants_after_release_restore
            .iter()
            .any(|grant| grant.release.id == release_v13.id),
        "restoring a release must make its preserved grants active again"
    );

    Ok(())
}

struct RemoteToolProcessorFixture {
    tool: EnvironmentToolGrantWithDetails,
    grant: EnvironmentPluginGrantWithDetails,
}

impl RemoteToolProcessorFixture {
    async fn new(client: &RegistryServiceClientLive, env: &Environment) -> anyhow::Result<Self> {
        let tool = client
            .create_environment_tool_grant(
                &env.id.0,
                &EnvironmentToolGrantCreation {
                    release: ToolReleaseReference::ByCoordinates(ToolReleaseByCoordinates {
                        account: AccountEmail::new("builtin-tool-owner@golem.cloud"),
                        name: "read-file".try_into().unwrap(),
                        version: "0.4.2".into(),
                    }),
                    automatic: false,
                },
            )
            .await?;
        let grant = client
            .list_environment_environment_plugin_grants(&env.id.0)
            .await?
            .values
            .into_iter()
            .find(|grant| grant.plugin.name == "golem-otlp-exporter")
            .expect("built-in OTLP processor grant");
        Ok(Self { tool, grant })
    }

    fn request(&self, installer: AccountId, endpoint: &str) -> RemoteToolDeployment {
        let PluginSpecDto::OplogProcessor(processor) = &self.grant.plugin.spec;
        let mut request = filesystem_tool_request(&self.tool);
        request.agents.clear();
        request.configuration.provision.plugins = vec![InstalledPlugin {
            installation_id: PluginInstallationId::new(),
            installation_name: "audit".into(),
            environment_plugin_grant_id: Some(self.grant.id),
            priority: PluginPriority(0),
            parameters: BTreeMap::from([("endpoint".into(), json!(endpoint).to_string())]),
            plugin_registration_id: Some(self.grant.plugin.id),
            plugin_name: self.grant.plugin.name.clone(),
            plugin_version: self.grant.plugin.version.clone(),
            oplog_processor_component_id: Some(processor.component_id),
            oplog_processor_component_revision: Some(processor.component_revision),
            installed_by: installer,
        }];
        request
    }
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn remote_tool_processor_installation_accepts_named_grant_view(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let owner = ManualDeployEnv::new(deps).await?;
    let deployer = deps.user().await?;
    let denied_deployer = deps.user().await?;
    let fixture = RemoteToolProcessorFixture::new(&owner.client, &owner.env).await?;
    let environment = env_path(&owner.user, &owner.env);
    for (user, grant_name) in [
        (&deployer, fixture.grant.plugin.name.as_str()),
        (&denied_deployer, "unrelated-processor"),
    ] {
        let grantee = user.account_email.as_str();
        share_permissions(
            &owner.user,
            user,
            &format!("remote-tool-{grant_name}"),
            vec![
                format!("environment({environment}) @ {grantee} : view :"),
                format!("environment({environment}) @ {grantee} : view-deployment-plan :"),
                format!("environment({environment}) @ {grantee} : deploy :"),
                format!("environment.tool-grant({environment}) @ {grantee} : view : *"),
                format!(
                    "environment.plugin-grant({environment}) @ {grantee} : view : {grant_name}"
                ),
            ],
        )
        .await?;
    }
    let env_id = owner.env.id;
    let client = deployer.registry_service_client().await;
    let allowed_grants = client
        .list_environment_environment_plugin_grants(&env_id.0)
        .await?
        .values;
    assert_eq!(
        allowed_grants
            .iter()
            .map(|grant| grant.id)
            .collect::<Vec<_>>(),
        vec![fixture.grant.id],
    );

    let endpoint = "https://collector.example/audit";
    let denied_client = denied_deployer.registry_service_client().await;
    let plan = denied_client
        .get_environment_deployment_plan(&env_id.0)
        .await?;
    let mut errors = Vec::new();
    for (version, grant_id) in [
        ("hidden", fixture.grant.id),
        ("missing", EnvironmentPluginGrantId::new()),
    ] {
        let mut request = fixture.request(denied_deployer.account_id, endpoint);
        request.configuration.provision.plugins[0].environment_plugin_grant_id = Some(grant_id);
        let denied = denied_client
            .deploy_environment(
                &env_id.0,
                &DeploymentBuilder::from_plan(&plan, version)
                    .remote_tool(&fixture.tool, request)
                    .build()?,
            )
            .await;
        let Err(golem_client::Error::Item(RegistryServiceDeployEnvironmentError::Error400(body))) =
            denied
        else {
            panic!("expected deployment validation error for {version} grant, got {denied:?}");
        };
        assert_eq!(body.code, error_code::deployment_validation::FAILED);
        errors.push(
            body.errors
                .join("\n")
                .replace(&grant_id.to_string(), "<grant>"),
        );
    }
    assert_eq!(
        errors[0], errors[1],
        "the grant's existence must stay hidden"
    );

    let plan = client.get_environment_deployment_plan(&env_id.0).await?;
    let request = fixture.request(deployer.account_id, endpoint);
    let deployed = client
        .deploy_environment(
            &env_id.0,
            &DeploymentBuilder::from_plan(&plan, "allowed")
                .remote_tool(&fixture.tool, request.clone())
                .build()?,
        )
        .await?;
    let state = grpc_registry(deps)
        .get_tool_deployment_state_at_revision(env_id, deployed.revision)
        .await?
        .expect("deployed tool state");
    let [installed] = state.registered_tools[&request.name]
        .registration
        .configuration
        .provision
        .plugins
        .as_slice()
    else {
        panic!("expected one processor installation");
    };
    assert_eq!(
        installed.environment_plugin_grant_id,
        Some(fixture.grant.id)
    );
    assert_eq!(installed.installed_by, deployer.account_id);
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn remote_tool_processor_keeps_installer_across_two_account_deployments(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let owner = deps.user().await?;
    let redeployer = deps.user().await?;
    let (_, env) = owner.app_and_env().await?;
    let client = owner.registry_service_client().await;
    let redeployer_client = redeployer.registry_service_client().await;
    let environment = format!(
        "{}/{}/{}",
        owner.account_email.as_str(),
        env.application_name.0,
        env.name.0
    );
    let grantee = redeployer.account_email.as_str();
    client
        .create_permission_share(
            &owner.account_id.0,
            &PermissionShareCreation {
                target_account_email: redeployer.account_email.clone(),
                name: PermissionShareName("remote-processor-redeploy".into()),
                data: PermissionShareData {
                    lower_positive: vec![
                        format!("environment({environment}) @ {grantee} : view :"),
                        format!("environment({environment}) @ {grantee} : view-deployment-plan :"),
                        format!("environment({environment}) @ {grantee} : deploy :"),
                        format!("environment.tool-grant({environment}) @ {grantee} : view : *"),
                    ],
                    lower_negative: vec![],
                    upper_positive: vec![],
                    upper_negative: vec![],
                },
            },
        )
        .await?;
    let fixture = RemoteToolProcessorFixture::new(&client, &env).await?;
    let tool = &fixture.tool;
    let mut initial = None;
    let registry = deps.registry_service();
    let grpc = GrpcRegistryService::new(&GrpcRegistryServiceConfig {
        host: registry.grpc_host(),
        port: registry.grpc_port(),
        client_config: GrpcClientConfig::default(),
        invalidation_event_subscriber: Default::default(),
    });

    for (deployer_client, deployer, version) in [
        (&client, owner.account_id, "first"),
        (&redeployer_client, redeployer.account_id, "second"),
        (&redeployer_client, redeployer.account_id, "after-rollback"),
    ] {
        let request = fixture.request(deployer, &format!("https://collector.example/{version}"));
        let request_id = request.configuration.provision.plugins[0].installation_id;
        let parameters = &request.configuration.provision.plugins[0].parameters;
        let plan = deployer_client
            .get_environment_deployment_plan(&env.id.0)
            .await?;
        if version == "first" {
            let denied = redeployer_client
                .deploy_environment(
                    &env.id.0,
                    &DeploymentBuilder::from_plan(&plan, "unauthorized-installation")
                        .remote_tool(tool, request.clone())
                        .build()?,
                )
                .await;
            assert_matches!(
                denied,
                Err(golem_client::Error::Item(RegistryServiceDeployEnvironmentError::Error400(body)))
                    if body.code == error_code::deployment_validation::FAILED
            );
        }
        if version != "after-rollback" {
            let mut invalid = request.clone();
            invalid.configuration.provision.plugins[0]
                .parameters
                .insert("endpoint".into(), "12".into());
            let rejected = deployer_client
                .deploy_environment(
                    &env.id.0,
                    &DeploymentBuilder::from_plan(&plan, "invalid")
                        .remote_tool(tool, invalid)
                        .build()?,
                )
                .await;
            let Err(golem_client::Error::Item(RegistryServiceDeployEnvironmentError::Error400(
                body,
            ))) = rejected
            else {
                panic!("expected invalid processor config to fail deployment, got {rejected:?}");
            };
            assert_eq!(body.code, error_code::deployment_validation::FAILED);
            assert!(
                body.errors
                    .iter()
                    .any(|error| error.contains("declared config type")),
                "{body:?}"
            );
        }
        if version == "second" {
            let mut forged = request.clone();
            forged.configuration.provision.plugins[0]
                .plugin_version
                .push_str("-forged");
            let rejected = deployer_client
                .deploy_environment(
                    &env.id.0,
                    &DeploymentBuilder::from_plan(&plan, "forged-processor-pin")
                        .remote_tool(tool, forged)
                        .build()?,
                )
                .await;
            let Err(golem_client::Error::Item(RegistryServiceDeployEnvironmentError::Error400(
                body,
            ))) = rejected
            else {
                panic!("expected a changed processor pin to fail deployment, got {rejected:?}");
            };
            assert!(
                body.errors
                    .iter()
                    .any(|error| error.contains("Invalid processor installations")),
                "{body:?}"
            );
        }
        let deployment = deployer_client
            .deploy_environment(
                &env.id.0,
                &DeploymentBuilder::from_plan(&plan, version)
                    .remote_tool(tool, request.clone())
                    .build()?,
            )
            .await?;
        let state = grpc
            .get_tool_deployment_state_at_revision(env.id, deployment.revision)
            .await?
            .expect("deployed tool state");
        let [installed] = state.registered_tools[&request.name]
            .registration
            .configuration
            .provision
            .plugins
            .as_slice()
        else {
            panic!("expected exactly one processor installation");
        };
        assert_ne!(installed.installation_id, request_id);
        assert_eq!(installed.installed_by, owner.account_id);
        assert_eq!(&installed.parameters, parameters);
        if let Some((initial_id, initial_revision)) = initial {
            assert_eq!(installed.installation_id, initial_id);
            if version == "second" {
                let rollback = client
                    .rollback_environment(
                        &env.id.0,
                        &DeploymentRollback {
                            current_revision: deployment.current_revision,
                            deployment_revision: initial_revision,
                        },
                    )
                    .await?;
                assert_eq!(rollback.revision, initial_revision);
                assert_ne!(rollback.current_revision, deployment.current_revision);
            }
        } else {
            initial = Some((installed.installation_id, deployment.revision));
        }
    }
    Ok(())
}

#[test]
#[timeout("12m")]
#[tracing::instrument]
async fn cross_account_tool_release_lifecycle_reaches_snapshot_activation(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let publisher_test = ManualDeployEnv::new(deps).await?;
    let consumer = Consumer::new(deps).await?;
    let publisher = Publisher::new(deps, publisher_test).await?;

    let release_v12 = publisher.publish_search("1.2.0").await?;
    assert_eq!(release_v12.lifecycle, ToolReleaseLifecycle::Published);

    check_release_privacy(&publisher, &consumer, &release_v12).await?;
    let grant_v12 = grant_v12(&publisher, &consumer, &release_v12).await?;
    check_ungranted_environment_rejects(&consumer, &grant_v12, &release_v12).await?;
    let consumer_v12 = deploy_consumer_v12(&consumer, &grant_v12, &release_v12).await?;

    let release_v13 = publish_v13(&publisher).await?;
    check_consumer_pinned_to_v12(&consumer, &consumer_v12).await?;
    let grant_v13 = deploy_consumer_v13(&consumer, &release_v13, &consumer_v12).await?;

    check_revocation_keeps_snapshot(&consumer, &consumer_v12, &grant_v13).await?;
    check_depublication_keeps_snapshot(
        &publisher,
        &consumer,
        &consumer_v12,
        &grant_v13,
        &release_v12,
        &release_v13,
    )
    .await?;
    check_restore_reactivates_grants(&publisher, &consumer, &release_v12, &release_v13).await?;

    Ok(())
}

/// An environment with the streaming caller and provider, grants of the built-in `read-file`
/// and `write-file` tools and of the built-in `path-policy` middleware, and the requests that
/// deploy them.
struct PathPolicyFixture {
    test: ManualDeployEnv,
    caller: ComponentDto,
    tool_grants: Vec<EnvironmentToolGrantWithDetails>,
    remote_tools: Vec<RemoteToolDeployment>,
    middleware_grant: EnvironmentToolMiddlewareGrantWithDetails,
    installation: ToolMiddlewareInstallation,
}

impl PathPolicyFixture {
    async fn new(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let test = ManualDeployEnv::new(deps).await?;
        let caller = test
            .user
            .component(&test.env.id, "golem_it_tool_streaming_rust_caller_release")
            .name("golem-it:path-policy-caller")
            .unique()
            .store()
            .await?;
        test.user
            .component(
                &test.env.id,
                "golem_it_tool_streaming_rust_provider_release",
            )
            .name("golem-it:path-policy-streaming-provider")
            .unique()
            .with_tool_agent_binding("streaming", "ToolStreamingCaller")?
            .store()
            .await?;
        let builtin_account = AccountEmail::new("builtin-tool-owner@golem.cloud");

        let mut tool_grants = Vec::new();
        let mut remote_tools = Vec::new();
        for name in ["read-file", "write-file"] {
            let grant = test
                .client
                .create_environment_tool_grant(
                    &test.env.id.0,
                    &EnvironmentToolGrantCreation {
                        release: ToolReleaseReference::ByCoordinates(ToolReleaseByCoordinates {
                            account: builtin_account.clone(),
                            name: ToolName::try_from(name).unwrap(),
                            version: "0.4.2".to_string(),
                        }),
                        automatic: false,
                    },
                )
                .await?;
            remote_tools.push(filesystem_tool_request(&grant));
            tool_grants.push(grant);
        }

        let middleware_grant = test
            .client
            .create_environment_tool_middleware_grant(
                &test.env.id.0,
                &EnvironmentToolMiddlewareGrantCreation {
                    release: ToolMiddlewareReleaseReference::ByCoordinates(
                        ToolMiddlewareReleaseByCoordinates {
                            account: builtin_account.clone(),
                            name: ToolMiddlewareName::try_from("path-policy").unwrap(),
                            version: "0.1.2".to_string(),
                        },
                    ),
                    automatic: false,
                },
            )
            .await?;
        let installation = ToolMiddlewareInstallation {
            name: ToolMiddlewareName::try_from("path-policy").unwrap(),
            version: Some("0.1.2".to_string()),
            parameters: NormalizedJsonValue::new(json!({
                "base": "/",
                "allowed_roots": [{
                    "path": "workspace/path-policy",
                    "operations": ["read", "write"]
                }]
            })),
            account: Some(builtin_account),
            secret_keys_readable: None,
            secret_keys_revealable: None,
            filesystem_access: ToolFilesystemAccess::Allowed,
        };

        Ok(Self {
            test,
            caller,
            tool_grants,
            remote_tools,
            middleware_grant,
            installation,
        })
    }

    /// A deployment of the granted filesystem tools, as `remote_tools` requests them, and of
    /// the granted `path-policy` middleware release.
    fn tool_deployment(&self, plan: &DeploymentPlan, version: &str) -> DeploymentBuilder {
        let mut builder = DeploymentBuilder::from_plan(plan, version);
        for (grant, request) in self.tool_grants.iter().zip(&self.remote_tools) {
            builder = builder.remote_tool(grant, request.clone());
        }
        builder.remote_middleware(
            &self.middleware_grant,
            path_policy_request(&self.middleware_grant),
        )
    }
}

async fn deploy_environment_wide_policy(fixture: &PathPolicyFixture) -> anyhow::Result<()> {
    let PathPolicyFixture {
        test,
        caller,
        installation,
        ..
    } = fixture;
    let user = &test.user;

    let plan = test.plan().await?;
    let mut built = fixture
        .tool_deployment(&plan, "path-policy-e2e")
        .universal_middleware(installation.clone())
        .build()?;
    built.agent_secret_defaults =
        fixture_agent_secret_defaults("golem_it_tool_streaming_rust_caller_release");
    let deployment = test.deploy(&built).await?;

    let summary = test
        .client
        .get_deployment_summary(&test.env.id.0, deployment.revision.into())
        .await?;
    assert_eq!(summary.remote_tools.len(), 2);
    assert_eq!(summary.remote_tool_middlewares.len(), 1);
    assert_eq!(summary.universal_tool_middlewares.len(), 1);

    // The universal middleware wraps the streaming tool
    let environment_agent = agent_key!("ToolStreamingCaller", "path-policy-environment-wide");
    user.start_agent(&caller.id, environment_agent.clone())
        .await?;
    assert_echo_stream(user, caller, &environment_agent).await?;
    let environment_worker = lookup_keyed_agent(user, caller, &environment_agent).await?;
    let environment_oplog = user
        .get_oplog(&environment_worker, OplogIndex::INITIAL)
        .await?;
    assert!(
        !environment_oplog
            .entity_starts_with_parent(
                PublicAgentEntityKind::Tool,
                "streaming",
                PublicAgentEntityKind::ToolMiddleware,
                "path-policy",
            )
            .is_empty()
    );

    Ok(())
}

async fn check_selective_policy(fixture: &mut PathPolicyFixture) -> anyhow::Result<()> {
    let plan = fixture.test.plan().await?;
    selective_path_policy_bindings(&mut fixture.remote_tools, fixture.installation.clone());
    let built = fixture
        .tool_deployment(&plan, "path-policy-selective")
        .build()?;
    fixture.test.deploy(&built).await?;

    let PathPolicyFixture { test, caller, .. } = &*fixture;
    let user = &test.user;

    // An allowed write and read through the wrapped write-file tool
    let allowed_path = "workspace/path-policy/agent-a.txt";
    let content = "agent-a-content";
    let agent_a = agent_key!("ToolStreamingCaller", "path-policy-a");
    user.start_agent(&caller.id, agent_a.clone()).await?;
    let allowed = user
        .invoke_and_await_agent(
            caller,
            &agent_a,
            "filesystem_policy_write_read",
            data_value!(allowed_path, content),
        )
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    assert_eq!(
        allowed,
        Ok(vec![
            "created".to_string(),
            content.len().to_string(),
            content.to_string(),
            "1".to_string(),
            "1".to_string(),
            "none".to_string(),
        ])
    );

    // The unselected streaming tool still streams
    assert_echo_stream(user, caller, &agent_a).await?;

    let worker_a = lookup_keyed_agent(user, caller, &agent_a).await?;
    let before_denial = user.get_oplog(&worker_a, OplogIndex::INITIAL).await?;
    let write_starts_before = before_denial
        .entity_starts(PublicAgentEntityKind::Tool, "write-file")
        .len();
    let middleware_starts_before = before_denial
        .entity_starts(PublicAgentEntityKind::ToolMiddleware, "path-policy")
        .len();
    assert_eq!(write_starts_before, 1);
    assert_eq!(
        before_denial
            .entity_starts(PublicAgentEntityKind::Tool, "streaming")
            .len(),
        1,
        "the unselected streaming tool must still execute"
    );
    assert!(
        before_denial
            .entity_starts_with_parent(
                PublicAgentEntityKind::Tool,
                "streaming",
                PublicAgentEntityKind::ToolMiddleware,
                "path-policy",
            )
            .is_empty(),
        "selective path-policy middleware must not wrap the streaming tool"
    );

    // An outside-root write is denied by the middleware, before the leaf tool runs
    let denied = user
        .invoke_and_await_agent(
            caller,
            &agent_a,
            "filesystem_policy_write_read",
            data_value!("workspace-other/denied.txt", "denied"),
        )
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    assert_eq!(
        denied,
        Err(concat!(
            "path-policy-denied|write|path|workspace-other/denied.txt|",
            "/workspace-other/denied.txt|workspace/path-policy|",
            "resolved path is outside every root allowed for this operation"
        )
        .to_string()),
        "outside-root write must preserve and decode the structured policy denial"
    );
    let after_denial = user.get_oplog(&worker_a, OplogIndex::INITIAL).await?;
    assert_eq!(
        after_denial
            .entity_starts(PublicAgentEntityKind::Tool, "write-file")
            .len(),
        write_starts_before,
        "denial must happen before leaf dispatch"
    );
    assert_eq!(
        after_denial
            .entity_starts(PublicAgentEntityKind::ToolMiddleware, "path-policy")
            .len(),
        middleware_starts_before + 1
    );

    // A second agent does not see the first agent's file, and read-file runs unwrapped
    let agent_b = agent_key!("ToolStreamingCaller", "path-policy-b");
    user.start_agent(&caller.id, agent_b.clone()).await?;
    let isolated_read = user
        .invoke_and_await_agent(
            caller,
            &agent_b,
            "filesystem_policy_read",
            data_value!(allowed_path),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(
        isolated_read
            .as_ref()
            .is_err_and(|error| error.contains("not-found")),
        "a second agent must not see the first agent's allowed file: {isolated_read:?}"
    );
    let worker_b = lookup_keyed_agent(user, caller, &agent_b).await?;
    let agent_b_oplog = user.get_oplog(&worker_b, OplogIndex::INITIAL).await?;
    assert_eq!(
        agent_b_oplog
            .entity_starts(PublicAgentEntityKind::Tool, "read-file")
            .len(),
        1
    );
    assert_eq!(
        agent_b_oplog
            .entity_starts(PublicAgentEntityKind::ToolMiddleware, "path-policy")
            .len(),
        0,
        "selective path-policy middleware must not wrap read-file"
    );

    Ok(())
}

async fn check_policy_without_filesystem_access(
    mut fixture: PathPolicyFixture,
) -> anyhow::Result<()> {
    let incapable_installation = ToolMiddlewareInstallation {
        filesystem_access: ToolFilesystemAccess::Unset,
        ..fixture.installation.clone()
    };
    selective_path_policy_bindings(&mut fixture.remote_tools, incapable_installation);
    let plan = fixture.test.plan().await?;
    let built = fixture
        .tool_deployment(&plan, "path-policy-no-filesystem")
        .build()?;
    fixture.test.deploy(&built).await?;

    let PathPolicyFixture { test, caller, .. } = &fixture;
    let user = &test.user;

    let agent_c = agent_key!("ToolStreamingCaller", "path-policy-no-filesystem");
    user.start_agent(&caller.id, agent_c.clone()).await?;
    let missing_access = user
        .invoke_and_await_agent(
            caller,
            &agent_c,
            "filesystem_policy_write_read",
            data_value!("workspace/path-policy/no-access.txt", "denied"),
        )
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    assert!(
        missing_access.as_ref().is_err_and(|error| {
            error.starts_with(concat!(
                "path-policy-denied|write|path|workspace/path-policy/no-access.txt|",
                "/workspace/path-policy/no-access.txt|workspace/path-policy|"
            )) && error.contains("failed to inspect owner-filesystem root '/'")
        }),
        "missing middleware filesystem access must return a structured policy denial: {missing_access:?}"
    );
    let worker_c = lookup_keyed_agent(user, caller, &agent_c).await?;
    let agent_c_oplog = user.get_oplog(&worker_c, OplogIndex::INITIAL).await?;
    assert_eq!(
        agent_c_oplog
            .entity_starts(PublicAgentEntityKind::Tool, "write-file")
            .len(),
        0,
        "missing middleware filesystem access must deny before leaf dispatch"
    );
    assert_eq!(
        agent_c_oplog
            .entity_starts(PublicAgentEntityKind::ToolMiddleware, "path-policy")
            .len(),
        1
    );

    Ok(())
}

#[test]
#[timeout("12m")]
#[tracing::instrument]
async fn built_in_path_policy_can_wrap_only_a_selected_filesystem_tool(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let mut fixture = PathPolicyFixture::new(deps).await?;

    deploy_environment_wide_policy(&fixture).await?;
    check_selective_policy(&mut fixture).await?;
    check_policy_without_filesystem_access(fixture).await?;

    Ok(())
}

#[test]
#[timeout("5m")]
#[tracing::instrument]
async fn tool_middleware_lookup_with_invalid_name_keeps_registry_serving(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let (_, env) = user.app_and_env().await?;
    let deployment = user.deploy_environment(env.id).await?;

    let service = deps.registry_service();
    let raw_client = service.base_http_client().await;
    let base_url = format!(
        "http://{}:{}/v1/envs/{}/deployments/{}/tool-middlewares",
        service.http_host(),
        service.http_port(),
        env.id.0,
        deployment.revision
    );

    // A name that breaks the tool-name rules must not stop the registry process.
    let invalid = raw_client
        .get(format!("{base_url}/Audit_Log"))
        .bearer_auth(user.token.secret())
        .send()
        .await?;
    assert!(
        invalid.status().is_client_error(),
        "unexpected status {}",
        invalid.status()
    );

    // A valid name that the deployment does not hold used to reach the panicking branch.
    let absent = raw_client
        .get(format!("{base_url}/audit-log"))
        .bearer_auth(user.token.secret())
        .send()
        .await?;
    assert_eq!(absent.status(), reqwest::StatusCode::NOT_FOUND);
    let absent: serde_json::Value = absent.json().await?;
    assert_eq!(absent["code"], "TOOL_NOT_FOUND");

    let list = raw_client
        .get(&base_url)
        .bearer_auth(user.token.secret())
        .send()
        .await?;
    assert_eq!(list.status(), reqwest::StatusCode::OK);

    Ok(())
}

/// Redeployments of the `it_agent_counters_release` component with its agent type declarations
/// changed; the component's WASM stays the same.
struct CounterRedeploys {
    test: ManualDeployEnv,
    component: ComponentDto,
    current_revision: Option<CurrentDeploymentRevision>,
}

impl CounterRedeploys {
    /// Updates the component with its agent type declarations changed by `change` and deploys
    /// it as `version`. Agent types that `change` adds get initial permissions for the test
    /// user's account.
    async fn deploy(
        &mut self,
        version: &str,
        change: impl FnOnce(&mut Vec<AgentTypeSchema>),
    ) -> Result<CurrentDeployment, golem_client::Error<RegistryServiceDeployEnvironmentError>> {
        let mut agent_types: Vec<_> = self
            .component
            .metadata
            .agent_types
            .iter()
            .map(|agent_type| agent_type.declaration.clone())
            .collect();
        change(&mut agent_types);
        let mut provision_config_updates = BTreeMap::new();
        for agent_type in &agent_types {
            if !self
                .component
                .metadata
                .agent_type_provision_configs
                .contains_key(&agent_type.type_name)
            {
                provision_config_updates.insert(
                    agent_type.type_name.clone(),
                    AgentTypeProvisionConfigUpdate {
                        initial_permissions: Some(
                            AgentTypeInitialPermissions::default_for_recipient(
                                RecipientPattern::Account {
                                    account: self.test.user.account_email.clone(),
                                },
                            ),
                        ),
                        ..Default::default()
                    },
                );
            }
        }
        self.component = self
            .test
            .client
            .update_component(
                &self.component.id.0,
                &ComponentUpdate {
                    agent_types: Some(agent_types),
                    agent_type_provision_config_updates: Some(provision_config_updates),
                    ..component_update(self.component.revision)
                },
                None::<Vec<u8>>,
                None::<Vec<u8>>,
            )
            .await
            .expect("component update");
        let plan = self
            .test
            .client
            .get_environment_deployment_plan(&self.test.env.id.0)
            .await
            .expect("deployment plan");
        let deployment = self
            .test
            .deploy(&DeploymentCreation {
                current_revision: self.current_revision,
                ..deployment_from_plan(&plan, version)
            })
            .await?;
        self.current_revision = Some(deployment.current_revision);
        Ok(deployment)
    }
}

fn counter_constructor(agent_types: &mut [AgentTypeSchema]) -> &mut Vec<NamedField> {
    let counter = agent_types
        .iter_mut()
        .find(|agent_type| agent_type.type_name.0 == "Counter")
        .expect("Counter agent type");
    let InputSchema::Parameters(fields) = &mut counter.constructor.input_schema;
    fields
}

fn retype_counter_id(agent_types: &mut [AgentTypeSchema]) {
    counter_constructor(agent_types)[0].schema = SchemaType::u64();
}

fn assert_incompatible_constructor_change(
    result: Result<CurrentDeployment, golem_client::Error<RegistryServiceDeployEnvironmentError>>,
) {
    let Err(golem_client::Error::Item(RegistryServiceDeployEnvironmentError::Error400(body))) =
        result
    else {
        panic!("expected a deployment validation error, got {result:?}");
    };
    assert_eq!(body.code, error_code::deployment_validation::FAILED);
    let expected_prefix = format!(
        "{}: Agent type Counter ",
        error_code::deployment_validation::INCOMPATIBLE_CONSTRUCTOR_CHANGE
    );
    assert!(
        body.errors
            .iter()
            .any(|error| error.starts_with(&expected_prefix)),
        "{:?}",
        body.errors
    );
}

#[test]
#[tracing::instrument]
async fn deploy_checks_constructor_changes_against_the_last_deployed_constructor(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let mut test = ManualDeployEnv::new(deps).await?;
    test.set_compatibility_check(true).await?;

    let component = test
        .user
        .component(&test.env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let original_counter = component
        .metadata
        .agent_types
        .iter()
        .find(|agent_type| agent_type.declaration.type_name.0 == "Counter")
        .expect("Counter agent type")
        .declaration
        .clone();
    let plan = test.plan().await?;
    let current_revision = Some(
        test.deploy(&deployment_from_plan(&plan, "0.0.1"))
            .await?
            .current_revision,
    );
    let mut counters = CounterRedeploys {
        test,
        component,
        current_revision,
    };

    // Retyping a deployed constructor parameter is rejected
    assert_incompatible_constructor_change(
        counters
            .deploy("0.0.2", |agent_types| retype_counter_id(agent_types))
            .await,
    );

    // Appending an optional parameter is accepted
    counters
        .deploy("0.0.3", |agent_types| {
            agent_types.retain(|agent_type| agent_type.type_name.0 != "Counter");
            agent_types.push(original_counter.clone());
            let mut appended = counter_constructor(agent_types)[0].clone();
            appended.name = "label".to_string();
            appended.schema = SchemaType::option(SchemaType::string());
            counter_constructor(agent_types).push(appended);
        })
        .await?;

    // Removing the agent type is accepted
    counters
        .deploy("0.0.4", |agent_types| {
            agent_types.retain(|agent_type| agent_type.type_name.0 != "Counter")
        })
        .await?;

    // Re-adding it is checked against the last deployed constructor
    assert_incompatible_constructor_change(
        counters
            .deploy("0.0.5", |agent_types| {
                let mut counter = original_counter.clone();
                let InputSchema::Parameters(fields) = &mut counter.constructor.input_schema;
                fields[0].schema = SchemaType::u64();
                agent_types.push(counter);
            })
            .await,
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deploy_warns_about_constructor_changes_when_compatibility_check_disabled(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;

    let component = test
        .user
        .component(&test.env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let plan = test.plan().await?;
    let current_revision = Some(
        test.deploy(&deployment_from_plan(&plan, "0.0.1"))
            .await?
            .current_revision,
    );
    let mut counters = CounterRedeploys {
        test,
        component,
        current_revision,
    };

    let deployment = counters
        .deploy("0.0.2", |agent_types| retype_counter_id(agent_types))
        .await?;
    assert_matches!(
        &deployment.validation_warnings[..],
        [DeployValidationWarning::IncompatibleConstructorChange(warning)]
            if warning.agent_type.0 == "Counter" && warning.path == "constructor.fields[0]"
    );

    Ok(())
}
