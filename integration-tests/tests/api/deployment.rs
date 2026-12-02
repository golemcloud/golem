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

use super::agent_secret::read_secret_value;
use golem_client::api::{
    RegistryServiceClient, RegistryServiceDeployEnvironmentError,
    RegistryServiceGetToolReleaseError, RegistryServiceRollbackEnvironmentError,
};
use golem_client::model::AgentSecretCreation;
use golem_client::model::DeploymentCreation;
use golem_common::model::Timestamp;
use golem_common::model::account::AccountEmail;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent_secret::{AgentSecretPath, CanonicalAgentSecretPath};
use golem_common::model::card::recipient::RecipientPattern;
use golem_common::model::component::{
    AgentTypeInitialPermissions, AgentTypeProvisionConfigUpdate, ComponentCreation, ComponentName,
    ComponentUpdate, InstalledPlugin, PluginInstallationId, PluginPriority,
    ToolDeploymentConfigCreation, ToolDeploymentConfigUpdate, ToolProvisionConfigCreation,
};
use golem_common::model::deployment::{
    DeploymentAgentSecretDefault, DeploymentPlan, DeploymentRollback, DeploymentVersion,
};
use golem_common::model::diff::RemoteToolMiddlewareDeployment as DiffRemoteToolMiddlewareDeployment;
use golem_common::model::diff::{
    Deployment as DiffDeployment, EffectiveToolBinding,
    RemoteToolDeployment as DiffRemoteToolDeployment, ToolMiddlewareBindingInput,
};
use golem_common::model::diff::{Hash, Hashable};
use golem_common::model::domain_registration::{Domain, DomainRegistrationCreation};
use golem_common::model::environment::EnvironmentCurrentDeploymentView;
use golem_common::model::environment::EnvironmentUpdate;
use golem_common::model::environment_tool_grant::{
    EnvironmentToolGrantCreation, EnvironmentToolGrantDeletion, EnvironmentToolGrantWithDetails,
};
use golem_common::model::environment_tool_middleware_grant::{
    EnvironmentToolMiddlewareGrantCreation, EnvironmentToolMiddlewareGrantWithDetails,
};
use golem_common::model::http_api_deployment::{
    HttpApiDeploymentAgentOptions, HttpApiDeploymentCreation,
};
use golem_common::model::json::NormalizedJsonValue;
use golem_common::model::oplog::{
    OplogIndex, PublicAgentEntityKind, PublicOplogEntry, PublicOplogEntryAttribution,
    PublicOplogEntryWithIndex,
};
use golem_common::model::optional_field_update::OptionalFieldUpdate;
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
    ToolReleaseByCoordinates, ToolReleaseById, ToolReleaseLifecycle, ToolReleaseReference,
};
use golem_common::schema::tool::{
    CommandBody, CommandNode, CommandTree, Doc, Globals, Positionals, Tool,
};
use golem_common::schema::validation::is_equivalent_cross_graph;
use golem_common::schema::{ExternalSchemaValue, FromSchema, SchemaGraph, SchemaType, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::clients::registry::{
    GrpcRegistryService, GrpcRegistryServiceConfig, RegistryService as _,
};
use golem_service_base::grpc::client::GrpcClientConfig;
use golem_service_base::storage::blob::fs::FileSystemBlobStorage;
use golem_service_base::storage::blob::{BlobStorageLabelledApi, BlobStorageNamespace};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::agents::lookup_keyed_agent;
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
        provision: ToolProvisionConfigCreation {
            config: NormalizedJsonValue::new(json!({})),
            env: BTreeMap::new(),
            plugin_installations: Vec::new(),
            files: BTreeMap::new(),
        },
        environment_binding: None,
        component_bindings: BTreeMap::new(),
        agent_bindings: BTreeMap::new(),
    }
}

fn consumer_secret_scope() -> SecretKeyScope {
    SecretKeyScope::Keys(BTreeSet::from([CanonicalAgentSecretPath(vec![
        "search".to_string(),
        "token".to_string(),
    ])]))
}

fn remote_tool_request(
    release: ToolReleaseReference,
    bind_to_host_api: bool,
) -> RemoteToolDeployment {
    let agent_bindings = if bind_to_host_api {
        BTreeMap::from([(
            AgentTypeName("GolemHostApi".to_string()),
            ToolBindingInput {
                version: None,
                parameters: NormalizedJsonValue::new(json!({"index": "consumer-documents"})),
                account: None,
                config_keys_readable: Default::default(),
                secret_keys_readable: consumer_secret_scope(),
                secret_keys_revealable: consumer_secret_scope(),
                filesystem_access: Default::default(),
                middleware: None,
                middleware_merge_mode: Default::default(),
            },
        )])
    } else {
        BTreeMap::new()
    };
    RemoteToolDeployment {
        name: ToolName::try_from("search").unwrap(),
        release,
        provision: ToolProvisionConfig {
            config: NormalizedJsonValue::new(json!({"tenant": "consumer"})),
            env: BTreeMap::from([("LOG_LEVEL".to_string(), "debug".to_string())]),
            plugins: Vec::new(),
            files: Vec::new(),
        },
        environment_binding: None,
        component_bindings: BTreeMap::new(),
        agent_bindings,
    }
}

fn remote_tool_hash_input(
    grant: &EnvironmentToolGrantWithDetails,
    bind_to_host_api: bool,
) -> DiffRemoteToolDeployment {
    let bindings = if bind_to_host_api {
        BTreeMap::from([(
            AgentTypeName("GolemHostApi".to_string()),
            EffectiveToolBinding {
                parameters: NormalizedJsonValue::new(json!({
                    "index": "consumer-documents"
                })),
                config_keys_readable: Default::default(),
                secret_keys_readable: consumer_secret_scope(),
                secret_keys_revealable: consumer_secret_scope(),
                filesystem_access: ToolFilesystemAccess::Unset,
            },
        )])
    } else {
        BTreeMap::new()
    };
    let agent_middleware_bindings = if bind_to_host_api {
        BTreeMap::from([(
            AgentTypeName("GolemHostApi".to_string()),
            ToolMiddlewareBindingInput {
                config_keys_readable: Default::default(),
                secret_keys_readable: consumer_secret_scope(),
                secret_keys_revealable: consumer_secret_scope(),
                middleware: None,
                middleware_merge_mode: None,
            },
        )])
    } else {
        BTreeMap::new()
    };
    DiffRemoteToolDeployment {
        release_id: grant.release.id,
        version: grant.release.version.clone(),
        source_digest: grant.release.source_digest,
        owner_account_id: grant.release_owner.id,
        owner_account_email: grant.release_owner.email.clone(),
        metadata_version: grant.release.metadata_version.clone(),
        metadata_digest: grant.release.metadata_digest,
        provision: (&ToolProvisionConfig {
            config: NormalizedJsonValue::new(json!({"tenant": "consumer"})),
            env: BTreeMap::from([("LOG_LEVEL".to_string(), "debug".to_string())]),
            plugins: Vec::new(),
            files: Vec::new(),
        })
            .into(),
        component_bindings: BTreeMap::new(),
        bindings,
        environment_middleware_binding: None,
        component_middleware_bindings: BTreeMap::new(),
        agent_middleware_bindings,
    }
}

fn add_remote_tool_hash_input(
    deployment: &mut DiffDeployment,
    remote: &RemoteToolDeployment,
    hash_input: DiffRemoteToolDeployment,
) {
    deployment
        .remote_tools
        .insert(remote.name.to_string(), hash_input.into());
}

fn filesystem_remote_tool(
    grant: &EnvironmentToolGrantWithDetails,
) -> (RemoteToolDeployment, DiffRemoteToolDeployment) {
    let agent_type = AgentTypeName("ToolStreamingCaller".to_string());
    let binding = ToolBindingInput {
        filesystem_access: ToolFilesystemAccess::Allowed,
        ..Default::default()
    };
    let request = RemoteToolDeployment {
        name: grant.release.name.clone(),
        release: ToolReleaseReference::ById(ToolReleaseById {
            release_id: grant.release.id,
        }),
        provision: ToolProvisionConfig::default(),
        environment_binding: None,
        component_bindings: BTreeMap::new(),
        agent_bindings: BTreeMap::from([(agent_type.clone(), binding.clone())]),
    };
    let hash_input = DiffRemoteToolDeployment {
        release_id: grant.release.id,
        version: grant.release.version.clone(),
        source_digest: grant.release.source_digest,
        owner_account_id: grant.release_owner.id,
        owner_account_email: grant.release_owner.email.clone(),
        metadata_version: grant.release.metadata_version.clone(),
        metadata_digest: grant.release.metadata_digest,
        provision: (&ToolProvisionConfig::default()).into(),
        component_bindings: BTreeMap::new(),
        bindings: BTreeMap::from([(
            agent_type.clone(),
            EffectiveToolBinding {
                parameters: binding.parameters.clone(),
                config_keys_readable: binding.config_keys_readable.clone(),
                secret_keys_readable: binding.secret_keys_readable.clone(),
                secret_keys_revealable: binding.secret_keys_revealable.clone(),
                filesystem_access: binding.filesystem_access,
            },
        )]),
        environment_middleware_binding: None,
        component_middleware_bindings: BTreeMap::new(),
        agent_middleware_bindings: BTreeMap::from([(
            agent_type,
            ToolMiddlewareBindingInput {
                config_keys_readable: binding.config_keys_readable,
                secret_keys_readable: binding.secret_keys_readable,
                secret_keys_revealable: binding.secret_keys_revealable,
                middleware: binding.middleware,
                middleware_merge_mode: binding.middleware_merge_mode,
            },
        )]),
    };
    (request, hash_input)
}

fn path_policy_remote_middleware(
    grant: &EnvironmentToolMiddlewareGrantWithDetails,
) -> (
    RemoteToolMiddlewareDeployment,
    DiffRemoteToolMiddlewareDeployment,
) {
    let provision = ToolProvisionConfig::default();
    (
        RemoteToolMiddlewareDeployment {
            name: grant.release.name.clone(),
            release: ToolMiddlewareReleaseReference::ById(ToolMiddlewareReleaseById {
                release_id: grant.release.id,
            }),
            provision: provision.clone(),
        },
        DiffRemoteToolMiddlewareDeployment::from_metadata(
            &grant.release,
            grant.release_owner.id,
            grant.release_owner.email.clone(),
            provision,
        ),
    )
}

fn selective_path_policy_bindings(
    remote_tools: &mut [RemoteToolDeployment],
    remote_tool_hash_inputs: &mut [DiffRemoteToolDeployment],
    installation: ToolMiddlewareInstallation,
) {
    let agent_type = AgentTypeName("ToolStreamingCaller".to_string());
    let index = remote_tools
        .iter()
        .position(|tool| tool.name.as_str() == "write-file")
        .unwrap();
    let binding = remote_tools[index]
        .agent_bindings
        .get_mut(&agent_type)
        .unwrap();
    binding.middleware = Some(vec![installation]);
    remote_tool_hash_inputs[index]
        .agent_middleware_bindings
        .insert(agent_type, ToolMiddlewareBindingInput::from(&*binding));
}

fn entity_start_count(
    oplog: &[PublicOplogEntryWithIndex],
    kind: PublicAgentEntityKind,
    name: &str,
) -> usize {
    oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(parameters)
                    if parameters.function_name == "golem::entity::invoke"
            ) && matches!(
                &entry.attribution,
                PublicOplogEntryAttribution::Entity(entity)
                    if entity.invocation.entity.kind == kind
                        && entity.invocation.entity.name == name
            )
        })
        .count()
}

fn entity_start_has_immediate_ancestor(
    oplog: &[PublicOplogEntryWithIndex],
    kind: PublicAgentEntityKind,
    name: &str,
    ancestor_kind: PublicAgentEntityKind,
    ancestor_name: &str,
) -> bool {
    oplog.iter().any(|entry| {
        matches!(
            &entry.entry,
            PublicOplogEntry::Start(parameters)
                if parameters.function_name == "golem::entity::invoke"
        ) && matches!(
            &entry.attribution,
            PublicOplogEntryAttribution::Entity(entity)
                if entity.invocation.entity.kind == kind
                    && entity.invocation.entity.name == name
                    && entity.ancestors.last().is_some_and(|ancestor|
                        ancestor.entity.kind == ancestor_kind
                            && ancestor.entity.name == ancestor_name
                    )
        )
    })
}

#[derive(Debug, FromSchema)]
struct StreamEvidence {
    output: Vec<u8>,
    chunks_read: u32,
    bytes_read: u64,
    output_closed: bool,
    completion: String,
}

fn deployment_creation(
    plan: &DeploymentPlan,
    version: &str,
    expected_deployment_hash: Hash,
    publish_tools: Vec<ToolName>,
    remote_tools: Vec<RemoteToolDeployment>,
) -> DeploymentCreation {
    DeploymentCreation {
        current_revision: plan.current_revision,
        expected_deployment_hash,
        version: DeploymentVersion(version.to_string()),
        agent_secret_defaults: Vec::new(),
        quota_resource_defaults: Vec::new(),
        retry_policy_defaults: Vec::new(),
        publish_tools,
        remote_tools,
        mcp_imports: Vec::new(),
        publish_tool_middlewares: Vec::new(),
        remote_tool_middlewares: Vec::new(),
        universal_tool_middlewares: Vec::new(),
        environment_tool_middleware_bindings: Default::default(),
        agent_tool_middleware_bindings: Default::default(),
        replace_incompatible_agent_secrets: false,
    }
}

fn external(value: SchemaValue) -> ExternalSchemaValue {
    ExternalSchemaValue::try_from(value).unwrap()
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
            .deploy_environment(
                &environment.id.0,
                &deployment_creation(&plan, "0.0.1", plan.deployment_hash, vec![], vec![]),
            )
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
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    user.component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    let plan = client.get_environment_deployment_plan(&env.id.0).await?;

    let deployment = client
        .deploy_environment(
            &env.id.0,
            &DeploymentCreation {
                current_revision: None,
                expected_deployment_hash: plan.deployment_hash,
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
            },
        )
        .await?;

    // plan hash and actual hash are the same
    assert_eq!(deployment.deployment_hash, plan.deployment_hash);

    // Can get hash and current revision from environment
    {
        let fetched_environment = client.get_environment(&env.id.0, None).await?;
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
        let fetched_deployment = client
            .get_deployment_summary(&env.id.0, deployment.revision.into())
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

#[test]
#[tracing::instrument]
async fn deploy_rejects_reset_secret_override_when_compatibility_check_enabled(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let env = client
        .update_environment(
            &env.id.0,
            &EnvironmentUpdate {
                current_revision: env.revision,
                name: None,
                compatibility_check: Some(true),
                tool_compatibility_mode: None,
                version_check: None,
                security_overrides: None,
            },
        )
        .await?;

    user.component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    let plan = client.get_environment_deployment_plan(&env.id.0).await?;

    let result = client
        .deploy_environment(
            &env.id.0,
            &DeploymentCreation {
                current_revision: None,
                expected_deployment_hash: plan.deployment_hash,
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
                replace_incompatible_agent_secrets: true,
            },
        )
        .await;

    assert!(matches!(
        result,
        Err(golem_client::Error::Item(
            RegistryServiceDeployEnvironmentError::Error400(_)
        ))
    ));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deploy_allows_reset_secret_override_when_compatibility_check_disabled(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let env = client
        .update_environment(
            &env.id.0,
            &EnvironmentUpdate {
                current_revision: env.revision,
                name: None,
                compatibility_check: Some(false),
                tool_compatibility_mode: None,
                version_check: None,
                security_overrides: None,
            },
        )
        .await?;

    user.component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    let plan = client.get_environment_deployment_plan(&env.id.0).await?;

    let deployment = client
        .deploy_environment(
            &env.id.0,
            &DeploymentCreation {
                current_revision: None,
                expected_deployment_hash: plan.deployment_hash,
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
                replace_incompatible_agent_secrets: true,
            },
        )
        .await?;

    assert_eq!(deployment.deployment_hash, plan.deployment_hash);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn fail_with_409_on_hash_mismatch(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    user.component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    {
        let result = client
            .deploy_environment(
                &env.id.0,
                &DeploymentCreation {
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
                },
            )
            .await;

        assert_matches!(
            result,
            Err(golem_client::Error::Item(
                RegistryServiceDeployEnvironmentError::Error409(_)
            ))
        );
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn get_component_version_from_previous_deployment(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    let plan_1 = client.get_environment_deployment_plan(&env.id.0).await?;

    let deployment_1 = client
        .deploy_environment(
            &env.id.0,
            &DeploymentCreation {
                current_revision: None,
                expected_deployment_hash: plan_1.deployment_hash,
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
            },
        )
        .await?;

    let updated_component = client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                package_metadata: None,
                current_revision: component.revision,
                config_schema: None,
                component_provision_config: None,
                agent_types: None,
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
                tools: None,
                tool_middlewares: None,
                tool_middleware_provision_config_updates: None,
                tool_deployment_config_updates: None,
                allow_incompatible_config: false,
            },
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await?;

    let plan_2 = client.get_environment_deployment_plan(&env.id.0).await?;

    let deployment_2 = client
        .deploy_environment(
            &env.id.0,
            &DeploymentCreation {
                current_revision: Some(deployment_1.current_revision),
                expected_deployment_hash: plan_2.deployment_hash,
                version: DeploymentVersion("0.0.2".to_string()),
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
            },
        )
        .await?;

    {
        let fetched_component = client
            .get_deployment_component(
                &env.id.0,
                deployment_1.revision.into(),
                &component.component_name.0,
            )
            .await?;
        assert_eq!(fetched_component, component);
    }

    {
        let fetched_component = client
            .get_deployment_component(
                &env.id.0,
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
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    // needs to be static as it's used for hash calculation
    let domain = Domain("full-deployment-test.golem.cloud".to_string());

    client
        .create_domain_registration(
            &env.id.0,
            &DomainRegistrationCreation {
                domain: domain.clone(),
            },
        )
        .await?;

    let component = user
        .component(&env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .store()
        .await?;

    let http_api_deployment_creation = HttpApiDeploymentCreation {
        scheme: Default::default(),
        domain: domain.clone(),
        agents: BTreeMap::from_iter([(
            AgentTypeName("HttpAgent".to_string()),
            HttpApiDeploymentAgentOptions::default(),
        )]),
        webhooks_prefix: HttpApiDeploymentCreation::default_webhooks_prefix(),
        openapi_endpoint_prefix: HttpApiDeploymentCreation::default_openapi_endpoint_prefix(),
    };

    let http_api_deployment = client
        .create_http_api_deployment(&env.id.0, &http_api_deployment_creation)
        .await?;

    let plan = client.get_environment_deployment_plan(&env.id.0).await?;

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

    let deployment = client
        .deploy_environment(
            &env.id.0,
            &DeploymentCreation {
                current_revision: None,
                expected_deployment_hash: plan.deployment_hash,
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
            },
        )
        .await?;
    assert_eq!(deployment.deployment_hash, plan.deployment_hash);

    {
        let fetched = client
            .get_deployment_summary(&env.id.0, deployment.revision.into())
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
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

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

        assert_matches!(
            result,
            Err(golem_client::Error::Item(
                RegistryServiceRollbackEnvironmentError::Error409(_)
            ))
        );
    }

    {
        let env = client.get_environment(&env.id.0, None).await?;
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
        let env = client.get_environment(&env.id.0, None).await?;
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
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    let deployment_1 = user.deploy_environment(env.id).await?;

    client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                package_metadata: None,
                current_revision: component.revision,
                config_schema: None,
                component_provision_config: None,
                agent_types: None,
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
                tools: None,
                tool_middlewares: None,
                tool_middleware_provision_config_updates: None,
                tool_deployment_config_updates: None,
                allow_incompatible_config: false,
            },
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await?;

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

#[test]
#[tracing::instrument]
async fn deploy_creates_missing_secret_from_default(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    user.component(&env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .store()
        .await?;

    let plan = client.get_environment_deployment_plan(&env.id.0).await?;

    let secret_path = vec!["secret".into()];

    client
        .deploy_environment(
            &env.id.0,
            &DeploymentCreation {
                current_revision: None,
                expected_deployment_hash: plan.deployment_hash,
                version: DeploymentVersion("0.0.1".to_string()),
                publish_tools: Vec::new(),
                publish_tool_middlewares: Vec::new(),
                remote_tool_middlewares: Vec::new(),
                universal_tool_middlewares: Vec::new(),
                environment_tool_middleware_bindings: Default::default(),
                agent_tool_middleware_bindings: Default::default(),
                remote_tools: Vec::new(),
                mcp_imports: Vec::new(),
                agent_secret_defaults: vec![DeploymentAgentSecretDefault {
                    path: AgentSecretPath(secret_path.clone()),
                    secret_value: json!("foo"),
                }],
                quota_resource_defaults: Vec::new(),
                retry_policy_defaults: Vec::new(),
                replace_incompatible_agent_secrets: false,
            },
        )
        .await?;

    let secrets = client.list_environment_agent_secrets(&env.id.0).await?;

    assert_eq!(secrets.values.len(), 4);
    let secret = secrets
        .values
        .iter()
        .find(|sec| sec.path.0 == secret_path)
        .unwrap();

    assert_eq!(secret.path.0, secret_path);
    assert_secret_type_is_string(&secret.secret_type);
    assert!(secret.has_value);
    assert_eq!(
        read_secret_value(deps, secret).await?,
        Some(SchemaValue::String("foo".to_string()))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deploy_ignores_default_if_secret_already_exists(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let secret_path = vec!["secret".into()];

    client
        .create_agent_secret(
            &env.id.0,
            &AgentSecretCreation {
                destinations: Vec::new(),
                path: AgentSecretPath(secret_path.clone()),
                secret_type: SchemaGraph::anonymous(SchemaType::string()),
                secret_value: Some(external(SchemaValue::String("bar".to_string()))),
            },
        )
        .await?;

    user.component(&env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .store()
        .await?;

    let plan = client.get_environment_deployment_plan(&env.id.0).await?;

    client
        .deploy_environment(
            &env.id.0,
            &DeploymentCreation {
                current_revision: None,
                expected_deployment_hash: plan.deployment_hash,
                version: DeploymentVersion("0.0.1".to_string()),
                publish_tools: Vec::new(),
                publish_tool_middlewares: Vec::new(),
                remote_tool_middlewares: Vec::new(),
                universal_tool_middlewares: Vec::new(),
                environment_tool_middleware_bindings: Default::default(),
                agent_tool_middleware_bindings: Default::default(),
                remote_tools: Vec::new(),
                mcp_imports: Vec::new(),
                agent_secret_defaults: vec![DeploymentAgentSecretDefault {
                    path: AgentSecretPath(secret_path.clone()),
                    secret_value: json!("foo"),
                }],
                quota_resource_defaults: Vec::new(),
                retry_policy_defaults: Vec::new(),
                replace_incompatible_agent_secrets: false,
            },
        )
        .await?;

    let secrets = client.list_environment_agent_secrets(&env.id.0).await?;

    assert_eq!(secrets.values.len(), 4);
    let secret = secrets
        .values
        .iter()
        .find(|sec| sec.path.0 == secret_path)
        .unwrap();

    assert_eq!(secret.path.0, secret_path);
    assert_secret_type_is_string(&secret.secret_type);

    // Existing value must be preserved
    assert!(secret.has_value);
    assert_eq!(
        read_secret_value(deps, secret).await?,
        Some(SchemaValue::String("bar".to_string()))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deploy_uses_default_if_secret_already_exists_with_no_value(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let secret_path = vec!["secret".into()];

    client
        .create_agent_secret(
            &env.id.0,
            &AgentSecretCreation {
                destinations: Vec::new(),
                path: AgentSecretPath(secret_path.clone()),
                secret_type: SchemaGraph::anonymous(SchemaType::string()),
                secret_value: None,
            },
        )
        .await?;

    user.component(&env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .store()
        .await?;

    let plan = client.get_environment_deployment_plan(&env.id.0).await?;

    client
        .deploy_environment(
            &env.id.0,
            &DeploymentCreation {
                current_revision: None,
                expected_deployment_hash: plan.deployment_hash,
                version: DeploymentVersion("0.0.1".to_string()),
                publish_tools: Vec::new(),
                publish_tool_middlewares: Vec::new(),
                remote_tool_middlewares: Vec::new(),
                universal_tool_middlewares: Vec::new(),
                environment_tool_middleware_bindings: Default::default(),
                agent_tool_middleware_bindings: Default::default(),
                remote_tools: Vec::new(),
                mcp_imports: Vec::new(),
                agent_secret_defaults: vec![DeploymentAgentSecretDefault {
                    path: AgentSecretPath(secret_path.clone()),
                    secret_value: json!("foo"),
                }],
                quota_resource_defaults: Vec::new(),
                retry_policy_defaults: Vec::new(),
                replace_incompatible_agent_secrets: false,
            },
        )
        .await?;

    let secrets = client.list_environment_agent_secrets(&env.id.0).await?;

    assert_eq!(secrets.values.len(), 4);
    let secret = secrets
        .values
        .iter()
        .find(|sec| sec.path.0 == secret_path)
        .unwrap();

    assert_eq!(secret.path.0, secret_path);
    assert_secret_type_is_string(&secret.secret_type);

    assert!(secret.has_value);
    assert_eq!(
        read_secret_value(deps, secret).await?,
        Some(SchemaValue::String("foo".to_string()))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deploy_fails_if_existing_secret_type_mismatches_default(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let secret_path = vec!["secret".into()];

    client
        .create_agent_secret(
            &env.id.0,
            &AgentSecretCreation {
                destinations: Vec::new(),
                path: AgentSecretPath(secret_path.clone()),
                secret_type: SchemaGraph::anonymous(SchemaType::bool()),
                secret_value: Some(external(SchemaValue::Bool(false))),
            },
        )
        .await?;

    user.component(&env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .store()
        .await?;

    let plan = client.get_environment_deployment_plan(&env.id.0).await?;

    let result = client
        .deploy_environment(
            &env.id.0,
            &DeploymentCreation {
                current_revision: None,
                expected_deployment_hash: plan.deployment_hash,
                version: DeploymentVersion("0.0.1".to_string()),
                publish_tools: Vec::new(),
                publish_tool_middlewares: Vec::new(),
                remote_tool_middlewares: Vec::new(),
                universal_tool_middlewares: Vec::new(),
                environment_tool_middleware_bindings: Default::default(),
                agent_tool_middleware_bindings: Default::default(),
                remote_tools: Vec::new(),
                mcp_imports: Vec::new(),
                agent_secret_defaults: vec![DeploymentAgentSecretDefault {
                    path: AgentSecretPath(secret_path.clone()),
                    secret_value: json!("abc"),
                }],
                quota_resource_defaults: Vec::new(),
                retry_policy_defaults: Vec::new(),
                replace_incompatible_agent_secrets: false,
            },
        )
        .await;

    assert_matches!(
        result,
        Err(golem_client::Error::Item(
            RegistryServiceDeployEnvironmentError::Error400(_)
        ))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deploy_fails_if_secret_default_mismatches_component(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let secret_path = vec!["secret".into()];

    user.component(&env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .store()
        .await?;

    let plan = client.get_environment_deployment_plan(&env.id.0).await?;

    let result = client
        .deploy_environment(
            &env.id.0,
            &DeploymentCreation {
                current_revision: None,
                expected_deployment_hash: plan.deployment_hash,
                version: DeploymentVersion("0.0.1".to_string()),
                publish_tools: Vec::new(),
                publish_tool_middlewares: Vec::new(),
                remote_tool_middlewares: Vec::new(),
                universal_tool_middlewares: Vec::new(),
                environment_tool_middleware_bindings: Default::default(),
                agent_tool_middleware_bindings: Default::default(),
                remote_tools: Vec::new(),
                mcp_imports: Vec::new(),
                agent_secret_defaults: vec![DeploymentAgentSecretDefault {
                    path: AgentSecretPath(secret_path.clone()),
                    secret_value: json!(false),
                }],
                quota_resource_defaults: Vec::new(),
                retry_policy_defaults: Vec::new(),
                replace_incompatible_agent_secrets: false,
            },
        )
        .await;

    assert_matches!(
        result,
        Err(golem_client::Error::Item(
            RegistryServiceDeployEnvironmentError::Error400(_)
        ))
    );

    Ok(())
}

#[test]
#[timeout("12m")]
#[tracing::instrument]
async fn cross_account_tool_release_lifecycle_reaches_snapshot_activation(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let publisher = deps.user().await?.with_auto_deploy(false);
    let publisher_client = publisher.registry_service_client().await;
    let (_, publisher_env) = publisher.app_and_env().await?;
    let consumer = deps.user().await?.with_auto_deploy(false);
    let consumer_client = consumer.registry_service_client().await;
    let (consumer_app, consumer_env) = consumer.app_and_env().await?;
    let other_consumer_env = consumer.env(&consumer_app.id).await?;
    let tool_name = ToolName::try_from("search").unwrap();

    let publisher_component = publisher_client
        .create_component(
            &publisher_env.id.0,
            &ComponentCreation {
                package_metadata: None,
                component_name: ComponentName::try_from("publisher-tools:search")
                    .map_err(anyhow::Error::msg)?,
                config_schema: Default::default(),
                component_provision_config: Default::default(),
                agent_types: Vec::new(),
                agent_type_provision_configs: BTreeMap::new(),
                tools: vec![cross_account_tool("1.2.0")],
                tool_middlewares: Vec::new(),
                tool_middleware_provision_configs: BTreeMap::new(),
                tool_deployment_configs: BTreeMap::from([(
                    tool_name.clone(),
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

    let publisher_plan = publisher_client
        .get_environment_deployment_plan(&publisher_env.id.0)
        .await?;
    let mut publisher_hash_input = publisher_plan.to_diffable();
    publisher_hash_input
        .published_tools
        .insert(tool_name.to_string());
    publisher_client
        .deploy_environment(
            &publisher_env.id.0,
            &deployment_creation(
                &publisher_plan,
                "publisher-1.2.0",
                publisher_hash_input.hash()?,
                vec![tool_name.clone()],
                Vec::new(),
            ),
        )
        .await?;

    let release_v12 = publisher_client
        .list_account_tool_releases(&publisher.account_id.0)
        .await?
        .values
        .into_iter()
        .find(|release| release.name == tool_name && release.version == "1.2.0")
        .expect("publisher deployment must create search@1.2.0");
    assert_eq!(release_v12.lifecycle, ToolReleaseLifecycle::Published);

    let published_source_deletion = publisher_client
        .delete_component(
            &publisher_component.id.0,
            publisher_component.revision.into(),
        )
        .await;
    assert!(
        published_source_deletion.is_err(),
        "a component revision referenced by a tool release and deployment snapshot must not be deleted"
    );

    assert_matches!(
        consumer_client.get_tool_release(&release_v12.id.0).await,
        Err(golem_client::Error::Item(
            RegistryServiceGetToolReleaseError::Error404(_)
        ))
    );

    let release_v12_coordinates = ToolReleaseReference::ByCoordinates(ToolReleaseByCoordinates {
        account: publisher.account_email.clone(),
        name: tool_name.clone(),
        version: "1.2.0".to_string(),
    });
    let grant_v12 = consumer_client
        .create_environment_tool_grant(
            &consumer_env.id.0,
            &EnvironmentToolGrantCreation {
                release: release_v12_coordinates,
                automatic: false,
            },
        )
        .await?;
    assert_eq!(grant_v12.release.id, release_v12.id);
    assert!(
        consumer_client
            .list_environment_tool_grants(&other_consumer_env.id.0)
            .await?
            .values
            .is_empty(),
        "a grant must not leak to another environment in the same account"
    );

    let other_plan = consumer_client
        .get_environment_deployment_plan(&other_consumer_env.id.0)
        .await?;
    let other_remote_hash_input = remote_tool_hash_input(&grant_v12, false);
    let other_remote_request = remote_tool_request(
        ToolReleaseReference::ById(ToolReleaseById {
            release_id: release_v12.id,
        }),
        false,
    );
    let mut other_hash_input = other_plan.to_diffable();
    add_remote_tool_hash_input(
        &mut other_hash_input,
        &other_remote_request,
        other_remote_hash_input,
    );
    let ungranted_deploy = consumer_client
        .deploy_environment(
            &other_consumer_env.id.0,
            &deployment_creation(
                &other_plan,
                "ungranted",
                other_hash_input.hash()?,
                Vec::new(),
                vec![other_remote_request],
            ),
        )
        .await;
    assert_matches!(
        ungranted_deploy,
        Err(golem_client::Error::Item(
            RegistryServiceDeployEnvironmentError::Error400(_)
        ))
    );

    let consumer_component = consumer
        .component(&consumer_env.id, "golem_it_host_api_tests_release")
        .name("consumer-tools:host-api")
        .unique()
        .store()
        .await?;
    let consumer_plan_v12 = consumer_client
        .get_environment_deployment_plan(&consumer_env.id.0)
        .await?;
    let remote_v12_hash_input = remote_tool_hash_input(&grant_v12, true);
    let remote_v12_hash = remote_v12_hash_input.hash()?;
    let remote_v12_request = remote_tool_request(
        ToolReleaseReference::ById(ToolReleaseById {
            release_id: release_v12.id,
        }),
        true,
    );
    let mut consumer_hash_input_v12 = consumer_plan_v12.to_diffable();
    add_remote_tool_hash_input(
        &mut consumer_hash_input_v12,
        &remote_v12_request,
        remote_v12_hash_input,
    );
    let consumer_deployment_v12 = consumer_client
        .deploy_environment(
            &consumer_env.id.0,
            &deployment_creation(
                &consumer_plan_v12,
                "consumer-1.2.0",
                consumer_hash_input_v12.hash()?,
                Vec::new(),
                vec![remote_v12_request],
            ),
        )
        .await?;
    let consumer_summary_v12 = consumer_client
        .get_deployment_summary(&consumer_env.id.0, consumer_deployment_v12.revision.into())
        .await?;
    assert_eq!(consumer_summary_v12.remote_tools.len(), 1);
    assert_eq!(consumer_summary_v12.remote_tools[0].hash, remote_v12_hash);

    let initial_agent = agent_key!("GolemHostApi", "remote-search-1-2");
    consumer
        .start_agent(&consumer_component.id, initial_agent.clone())
        .await?;
    let initial_result = consumer
        .invoke_and_await_agent(
            &consumer_component,
            &initial_agent,
            "tool_rpc_invoke_and_await_result",
            data_value!(tool_name.as_str(), Vec::<String>::new(), String::new()),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        initial_result.as_ref().is_err_and(|error| {
            error.contains("RemoteToolError")
                && error.contains("InvalidToolName")
                && error.contains(tool_name.as_str())
                && !error.contains("Denied")
                && !error.contains("NotFound")
        }),
        "a granted remote release must reach the admitted component dispatch boundary: {initial_result:?}"
    );

    let publisher_component_v13 = publisher_client
        .update_component(
            &publisher_component.id.0,
            &ComponentUpdate {
                package_metadata: None,
                current_revision: publisher_component.revision,
                config_schema: None,
                component_provision_config: None,
                agent_types: None,
                agent_type_provision_config_updates: None,
                tools: Some(vec![cross_account_tool("1.3.0")]),
                tool_middlewares: None,
                tool_middleware_provision_config_updates: None,
                tool_deployment_config_updates: Some(BTreeMap::from([(
                    tool_name.clone(),
                    ToolDeploymentConfigUpdate {
                        provision: None,
                        environment_binding: OptionalFieldUpdate::NoChange,
                        component_bindings: None,
                        agent_bindings: None,
                    },
                )])),
                allow_incompatible_config: false,
            },
            None::<File>,
            None::<File>,
        )
        .await?;
    assert_ne!(
        publisher_component_v13.revision,
        publisher_component.revision
    );
    let publisher_plan_v13 = publisher_client
        .get_environment_deployment_plan(&publisher_env.id.0)
        .await?;
    let mut publisher_hash_input_v13 = publisher_plan_v13.to_diffable();
    publisher_hash_input_v13
        .published_tools
        .insert(tool_name.to_string());
    publisher_client
        .deploy_environment(
            &publisher_env.id.0,
            &deployment_creation(
                &publisher_plan_v13,
                "publisher-1.3.0",
                publisher_hash_input_v13.hash()?,
                vec![tool_name.clone()],
                Vec::new(),
            ),
        )
        .await?;
    let release_v13 = publisher_client
        .list_account_tool_releases(&publisher.account_id.0)
        .await?
        .values
        .into_iter()
        .find(|release| release.name == tool_name && release.version == "1.3.0")
        .expect("publisher deployment must create search@1.3.0");

    let current_consumer_environment = consumer_client
        .get_environment(&consumer_env.id.0, None)
        .await?;
    let current_consumer_deployment = current_consumer_environment
        .current_deployment
        .expect("consumer environment must retain its current deployment");
    assert_eq!(
        current_consumer_deployment.deployment_revision,
        consumer_deployment_v12.revision
    );
    let still_pinned_summary = consumer_client
        .get_deployment_summary(
            &consumer_env.id.0,
            current_consumer_deployment.deployment_revision.into(),
        )
        .await?;
    assert_eq!(still_pinned_summary.remote_tools.len(), 1);
    assert_eq!(still_pinned_summary.remote_tools[0].hash, remote_v12_hash);

    let grant_v13 = consumer_client
        .create_environment_tool_grant(
            &consumer_env.id.0,
            &EnvironmentToolGrantCreation {
                release: ToolReleaseReference::ById(ToolReleaseById {
                    release_id: release_v13.id,
                }),
                automatic: false,
            },
        )
        .await?;
    let consumer_plan_v13 = consumer_client
        .get_environment_deployment_plan(&consumer_env.id.0)
        .await?;
    let remote_v13_hash_input = remote_tool_hash_input(&grant_v13, true);
    let remote_v13_hash = remote_v13_hash_input.hash()?;
    let remote_v13_request = remote_tool_request(
        ToolReleaseReference::ById(ToolReleaseById {
            release_id: release_v13.id,
        }),
        true,
    );
    let mut consumer_hash_input_v13 = consumer_plan_v13.to_diffable();
    add_remote_tool_hash_input(
        &mut consumer_hash_input_v13,
        &remote_v13_request,
        remote_v13_hash_input,
    );
    let consumer_deployment_v13 = consumer_client
        .deploy_environment(
            &consumer_env.id.0,
            &deployment_creation(
                &consumer_plan_v13,
                "consumer-1.3.0",
                consumer_hash_input_v13.hash()?,
                Vec::new(),
                vec![remote_v13_request],
            ),
        )
        .await?;
    let consumer_summary_v13 = consumer_client
        .get_deployment_summary(&consumer_env.id.0, consumer_deployment_v13.revision.into())
        .await?;
    assert_eq!(consumer_summary_v13.remote_tools.len(), 1);
    assert_eq!(consumer_summary_v13.remote_tools[0].hash, remote_v13_hash);
    assert_ne!(remote_v13_hash, remote_v12_hash);

    consumer_client
        .delete_environment_tool_grant(
            &grant_v13.grant.id.0,
            &EnvironmentToolGrantDeletion { automatic: false },
        )
        .await?;
    let revoked_agent = agent_key!("GolemHostApi", "remote-search-revoked");
    consumer
        .start_agent(&consumer_component.id, revoked_agent.clone())
        .await?;
    let revoked_result = consumer
        .invoke_and_await_agent(
            &consumer_component,
            &revoked_agent,
            "tool_rpc_invoke_and_await_result",
            data_value!(tool_name.as_str(), Vec::<String>::new(), String::new()),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        revoked_result.as_ref().is_err_and(|error| {
            error.contains("RemoteToolError")
                && error.contains("InvalidToolName")
                && error.contains(tool_name.as_str())
                && !error.contains("Denied")
                && !error.contains("NotFound")
        }),
        "grant revocation must not invalidate the current deployment snapshot: {revoked_result:?}"
    );

    consumer_client
        .restore_environment_tool_grant(&grant_v13.grant.id.0)
        .await?;
    let de_published = publisher_client
        .de_publish_tool_release(&release_v13.id.0)
        .await?;
    assert_eq!(de_published.lifecycle, ToolReleaseLifecycle::DePublished);
    let grants_after_depublication = consumer_client
        .list_environment_tool_grants(&consumer_env.id.0)
        .await?
        .values;
    assert_eq!(grants_after_depublication.len(), 1);
    assert_eq!(grants_after_depublication[0].release.id, release_v12.id);

    let de_published_agent = agent_key!("GolemHostApi", "remote-search-de-published");
    consumer
        .start_agent(&consumer_component.id, de_published_agent.clone())
        .await?;
    let de_published_result = consumer
        .invoke_and_await_agent(
            &consumer_component,
            &de_published_agent,
            "tool_rpc_invoke_and_await_result",
            data_value!(tool_name.as_str(), Vec::<String>::new(), String::new()),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        de_published_result.as_ref().is_err_and(|error| {
            error.contains("RemoteToolError")
                && error.contains("InvalidToolName")
                && error.contains(tool_name.as_str())
                && !error.contains("Denied")
                && !error.contains("NotFound")
        }),
        "de-publication must not invalidate the current deployment snapshot: {de_published_result:?}"
    );

    let restored_release = publisher_client
        .restore_tool_release(&release_v13.id.0)
        .await?;
    assert_eq!(restored_release.lifecycle, ToolReleaseLifecycle::Published);
    let grants_after_release_restore = consumer_client
        .list_environment_tool_grants(&consumer_env.id.0)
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
    let PluginSpecDto::OplogProcessor(processor) = grant.plugin.spec;
    let (mut request, mut remote_hash) = filesystem_remote_tool(&tool);
    request.agent_bindings.clear();
    remote_hash.bindings.clear();
    remote_hash.agent_middleware_bindings.clear();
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
        let request_id = PluginInstallationId::new();
        let parameters = BTreeMap::from([("service-name".into(), version.into())]);
        request.provision.plugins = vec![InstalledPlugin {
            installation_id: request_id,
            installation_name: "audit".into(),
            environment_plugin_grant_id: grant.id,
            priority: PluginPriority(0),
            parameters: parameters.clone(),
            plugin_registration_id: grant.plugin.id,
            plugin_name: grant.plugin.name.clone(),
            plugin_version: grant.plugin.version.clone(),
            oplog_processor_component_id: Some(processor.component_id),
            oplog_processor_component_revision: Some(processor.component_revision),
            installed_by: deployer,
        }];
        remote_hash.provision = (&request.provision).into();
        let plan = deployer_client
            .get_environment_deployment_plan(&env.id.0)
            .await?;
        let mut expected = plan.to_diffable();
        add_remote_tool_hash_input(&mut expected, &request, remote_hash.clone());
        let deployment = deployer_client
            .deploy_environment(
                &env.id.0,
                &deployment_creation(
                    &plan,
                    version,
                    expected.hash()?,
                    Vec::new(),
                    vec![request.clone()],
                ),
            )
            .await?;
        let state = grpc
            .get_tool_deployment_state_at_revision(env.id, deployment.revision)
            .await?
            .expect("deployed tool state");
        let [installed] = state.registered_tools[&request.name]
            .registration
            .provision
            .plugins
            .as_slice()
        else {
            panic!("expected exactly one processor installation");
        };
        assert_ne!(installed.installation_id, request_id);
        assert_eq!(installed.installed_by, owner.account_id);
        assert_eq!(installed.parameters, parameters);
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
async fn built_in_path_policy_can_wrap_only_a_selected_filesystem_tool(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;
    let caller = user
        .component(&env.id, "golem_it_tool_streaming_rust_caller_release")
        .name("golem-it:path-policy-caller")
        .unique()
        .store()
        .await?;
    user.component(&env.id, "golem_it_tool_streaming_rust_provider_release")
        .name("golem-it:path-policy-streaming-provider")
        .unique()
        .with_tool_agent_binding("streaming", "ToolStreamingCaller")?
        .store()
        .await?;
    let builtin_account = AccountEmail::new("builtin-tool-owner@golem.cloud");

    let mut remote_tools = Vec::new();
    let mut remote_tool_hash_inputs = Vec::new();
    for name in ["read-file", "write-file"] {
        let grant = client
            .create_environment_tool_grant(
                &env.id.0,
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
        let (request, hash_input) = filesystem_remote_tool(&grant);
        remote_tools.push(request);
        remote_tool_hash_inputs.push(hash_input);
    }

    let middleware_grant = client
        .create_environment_tool_middleware_grant(
            &env.id.0,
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
    let (remote_middleware, remote_middleware_hash_input) =
        path_policy_remote_middleware(&middleware_grant);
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

    let plan = client.get_environment_deployment_plan(&env.id.0).await?;
    let mut hash_input = plan.to_diffable();
    for (request, remote_hash_input) in remote_tools.iter().zip(&remote_tool_hash_inputs) {
        add_remote_tool_hash_input(&mut hash_input, request, remote_hash_input.clone());
    }
    hash_input.remote_tool_middleware_deployments.insert(
        remote_middleware.name.to_string(),
        remote_middleware_hash_input.into(),
    );
    hash_input.universal_tool_middlewares = vec![installation.clone()];
    let deployment = client
        .deploy_environment(
            &env.id.0,
            &DeploymentCreation {
                current_revision: plan.current_revision,
                expected_deployment_hash: hash_input.hash()?,
                version: DeploymentVersion("path-policy-e2e".to_string()),
                agent_secret_defaults: Vec::new(),
                quota_resource_defaults: Vec::new(),
                retry_policy_defaults: Vec::new(),
                publish_tools: Vec::new(),
                remote_tools: remote_tools.clone(),
                mcp_imports: Vec::new(),
                publish_tool_middlewares: Vec::new(),
                remote_tool_middlewares: vec![remote_middleware.clone()],
                universal_tool_middlewares: vec![installation.clone()],
                environment_tool_middleware_bindings: Default::default(),
                agent_tool_middleware_bindings: Default::default(),
                replace_incompatible_agent_secrets: false,
            },
        )
        .await?;
    let summary = client
        .get_deployment_summary(&env.id.0, deployment.revision.into())
        .await?;
    assert_eq!(summary.remote_tools.len(), 2);
    assert_eq!(summary.remote_tool_middlewares.len(), 1);
    assert_eq!(summary.universal_tool_middlewares.len(), 1);
    let environment_agent = agent_key!("ToolStreamingCaller", "path-policy-environment-wide");
    user.start_agent(&caller.id, environment_agent.clone())
        .await?;
    let stream_input = vec![0, 1, 255, 2, 3, 128, 4];
    let streamed = user
        .invoke_and_await_agent(
            &caller,
            &environment_agent,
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
    let environment_worker = lookup_keyed_agent(&user, &caller, &environment_agent).await?;
    let environment_oplog = user
        .get_oplog(&environment_worker, OplogIndex::INITIAL)
        .await?;
    assert!(entity_start_has_immediate_ancestor(
        &environment_oplog,
        PublicAgentEntityKind::Tool,
        "streaming",
        PublicAgentEntityKind::ToolMiddleware,
        "path-policy",
    ));

    let plan = client.get_environment_deployment_plan(&env.id.0).await?;
    let mut hash_input = plan.to_diffable();
    selective_path_policy_bindings(
        &mut remote_tools,
        &mut remote_tool_hash_inputs,
        installation.clone(),
    );
    hash_input.universal_tool_middlewares.clear();
    for (request, remote_hash_input) in remote_tools.iter().zip(&remote_tool_hash_inputs) {
        add_remote_tool_hash_input(&mut hash_input, request, remote_hash_input.clone());
    }
    client
        .deploy_environment(
            &env.id.0,
            &DeploymentCreation {
                current_revision: plan.current_revision,
                expected_deployment_hash: hash_input.hash()?,
                version: DeploymentVersion("path-policy-selective".to_string()),
                agent_secret_defaults: Vec::new(),
                quota_resource_defaults: Vec::new(),
                retry_policy_defaults: Vec::new(),
                publish_tools: Vec::new(),
                remote_tools: remote_tools.clone(),
                mcp_imports: Vec::new(),
                publish_tool_middlewares: Vec::new(),
                remote_tool_middlewares: vec![remote_middleware.clone()],
                universal_tool_middlewares: Vec::new(),
                environment_tool_middleware_bindings: Default::default(),
                agent_tool_middleware_bindings: Default::default(),
                replace_incompatible_agent_secrets: false,
            },
        )
        .await?;

    let allowed_path = "workspace/path-policy/agent-a.txt";
    let content = "agent-a-content";
    let agent_a = agent_key!("ToolStreamingCaller", "path-policy-a");
    user.start_agent(&caller.id, agent_a.clone()).await?;
    let allowed = user
        .invoke_and_await_agent(
            &caller,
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

    let stream_input = vec![0, 1, 255, 2, 3, 128, 4];
    let streamed = user
        .invoke_and_await_agent(
            &caller,
            &agent_a,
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

    let worker_a = lookup_keyed_agent(&user, &caller, &agent_a).await?;
    let before_denial = user.get_oplog(&worker_a, OplogIndex::INITIAL).await?;
    let write_starts_before =
        entity_start_count(&before_denial, PublicAgentEntityKind::Tool, "write-file");
    let middleware_starts_before = entity_start_count(
        &before_denial,
        PublicAgentEntityKind::ToolMiddleware,
        "path-policy",
    );
    assert_eq!(write_starts_before, 1);
    assert_eq!(
        entity_start_count(&before_denial, PublicAgentEntityKind::Tool, "streaming"),
        1,
        "the unselected streaming tool must still execute"
    );
    assert!(
        !entity_start_has_immediate_ancestor(
            &before_denial,
            PublicAgentEntityKind::Tool,
            "streaming",
            PublicAgentEntityKind::ToolMiddleware,
            "path-policy",
        ),
        "selective path-policy middleware must not wrap the streaming tool"
    );

    let denied = user
        .invoke_and_await_agent(
            &caller,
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
        entity_start_count(&after_denial, PublicAgentEntityKind::Tool, "write-file"),
        write_starts_before,
        "denial must happen before leaf dispatch"
    );
    assert_eq!(
        entity_start_count(
            &after_denial,
            PublicAgentEntityKind::ToolMiddleware,
            "path-policy"
        ),
        middleware_starts_before + 1
    );

    let agent_b = agent_key!("ToolStreamingCaller", "path-policy-b");
    user.start_agent(&caller.id, agent_b.clone()).await?;
    let isolated_read = user
        .invoke_and_await_agent(
            &caller,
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
    let worker_b = lookup_keyed_agent(&user, &caller, &agent_b).await?;
    let agent_b_oplog = user.get_oplog(&worker_b, OplogIndex::INITIAL).await?;
    assert_eq!(
        entity_start_count(&agent_b_oplog, PublicAgentEntityKind::Tool, "read-file"),
        1
    );
    assert_eq!(
        entity_start_count(
            &agent_b_oplog,
            PublicAgentEntityKind::ToolMiddleware,
            "path-policy"
        ),
        0,
        "selective path-policy middleware must not wrap read-file"
    );

    let mut incapable_installation = installation;
    incapable_installation.filesystem_access = ToolFilesystemAccess::Unset;
    selective_path_policy_bindings(
        &mut remote_tools,
        &mut remote_tool_hash_inputs,
        incapable_installation,
    );
    let plan = client.get_environment_deployment_plan(&env.id.0).await?;
    let mut hash_input = plan.to_diffable();
    for (request, remote_hash_input) in remote_tools.iter().zip(&remote_tool_hash_inputs) {
        add_remote_tool_hash_input(&mut hash_input, request, remote_hash_input.clone());
    }
    client
        .deploy_environment(
            &env.id.0,
            &DeploymentCreation {
                current_revision: plan.current_revision,
                expected_deployment_hash: hash_input.hash()?,
                version: DeploymentVersion("path-policy-no-filesystem".to_string()),
                agent_secret_defaults: Vec::new(),
                quota_resource_defaults: Vec::new(),
                retry_policy_defaults: Vec::new(),
                publish_tools: Vec::new(),
                remote_tools,
                mcp_imports: Vec::new(),
                publish_tool_middlewares: Vec::new(),
                remote_tool_middlewares: vec![remote_middleware],
                universal_tool_middlewares: Vec::new(),
                environment_tool_middleware_bindings: Default::default(),
                agent_tool_middleware_bindings: Default::default(),
                replace_incompatible_agent_secrets: false,
            },
        )
        .await?;

    let agent_c = agent_key!("ToolStreamingCaller", "path-policy-no-filesystem");
    user.start_agent(&caller.id, agent_c.clone()).await?;
    let missing_access = user
        .invoke_and_await_agent(
            &caller,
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
    let worker_c = lookup_keyed_agent(&user, &caller, &agent_c).await?;
    let agent_c_oplog = user.get_oplog(&worker_c, OplogIndex::INITIAL).await?;
    assert_eq!(
        entity_start_count(&agent_c_oplog, PublicAgentEntityKind::Tool, "write-file"),
        0,
        "missing middleware filesystem access must deny before leaf dispatch"
    );
    assert_eq!(
        entity_start_count(
            &agent_c_oplog,
            PublicAgentEntityKind::ToolMiddleware,
            "path-policy"
        ),
        1
    );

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

fn empty_deployment_creation(
    current_revision: Option<golem_common::model::deployment::CurrentDeploymentRevision>,
    expected_deployment_hash: Hash,
    version: &str,
) -> DeploymentCreation {
    DeploymentCreation {
        current_revision,
        expected_deployment_hash,
        version: DeploymentVersion(version.to_string()),
        agent_secret_defaults: Vec::new(),
        quota_resource_defaults: Vec::new(),
        retry_policy_defaults: Vec::new(),
        publish_tools: Vec::new(),
        remote_tools: Vec::new(),
        mcp_imports: Vec::new(),
        publish_tool_middlewares: Vec::new(),
        remote_tool_middlewares: Vec::new(),
        universal_tool_middlewares: Vec::new(),
        environment_tool_middleware_bindings: Default::default(),
        agent_tool_middleware_bindings: Default::default(),
        replace_incompatible_agent_secrets: false,
    }
}

/// Deploys the `it_agent_counters_release` component again with its agent type declarations
/// changed by `change`; the component's WASM stays the same. Agent types that `change` adds
/// get initial permissions for `account_email`.
async fn deploy_counters_with_declarations(
    client: &golem_client::api::RegistryServiceClientLive,
    env_id: &golem_common::model::environment::EnvironmentId,
    account_email: &AccountEmail,
    component: &mut golem_common::model::component::ComponentDto,
    current_revision: &mut Option<golem_common::model::deployment::CurrentDeploymentRevision>,
    version: &str,
    change: impl FnOnce(&mut Vec<golem_common::schema::AgentTypeSchema>),
) -> Result<
    golem_common::model::deployment::CurrentDeployment,
    golem_client::Error<RegistryServiceDeployEnvironmentError>,
> {
    let mut agent_types: Vec<_> = component
        .metadata
        .agent_types
        .iter()
        .map(|agent_type| agent_type.declaration.clone())
        .collect();
    change(&mut agent_types);
    let mut provision_config_updates = BTreeMap::new();
    for agent_type in &agent_types {
        if !component
            .metadata
            .agent_type_provision_configs
            .contains_key(&agent_type.type_name)
        {
            provision_config_updates.insert(
                agent_type.type_name.clone(),
                AgentTypeProvisionConfigUpdate {
                    initial_permissions: Some(AgentTypeInitialPermissions::default_for_recipient(
                        RecipientPattern::Account {
                            account: account_email.clone(),
                        },
                    )),
                    ..Default::default()
                },
            );
        }
    }
    *component = client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                package_metadata: None,
                current_revision: component.revision,
                config_schema: None,
                component_provision_config: None,
                agent_types: Some(agent_types),
                agent_type_provision_config_updates: Some(provision_config_updates),
                tools: None,
                tool_middlewares: None,
                tool_middleware_provision_config_updates: None,
                tool_deployment_config_updates: None,
                allow_incompatible_config: false,
            },
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await
        .expect("component update");
    let plan = client
        .get_environment_deployment_plan(&env_id.0)
        .await
        .expect("deployment plan");
    let deployment = client
        .deploy_environment(
            &env_id.0,
            &empty_deployment_creation(*current_revision, plan.deployment_hash, version),
        )
        .await?;
    *current_revision = Some(deployment.current_revision);
    Ok(deployment)
}

fn counter_constructor(
    agent_types: &mut [golem_common::schema::AgentTypeSchema],
) -> &mut Vec<golem_common::schema::NamedField> {
    let counter = agent_types
        .iter_mut()
        .find(|agent_type| agent_type.type_name.0 == "Counter")
        .expect("Counter agent type");
    let golem_common::schema::InputSchema::Parameters(fields) =
        &mut counter.constructor.input_schema;
    fields
}

fn retype_counter_id(agent_types: &mut [golem_common::schema::AgentTypeSchema]) {
    counter_constructor(agent_types)[0].schema = SchemaType::u64();
}

fn assert_incompatible_constructor_change(
    result: Result<
        golem_common::model::deployment::CurrentDeployment,
        golem_client::Error<RegistryServiceDeployEnvironmentError>,
    >,
) {
    let Err(golem_client::Error::Item(RegistryServiceDeployEnvironmentError::Error400(body))) =
        result
    else {
        panic!("expected a deployment validation error, got {result:?}");
    };
    assert!(
        body.errors
            .iter()
            .any(|error| error.starts_with("INCOMPATIBLE_CONSTRUCTOR_CHANGE: Agent type Counter ")),
        "{:?}",
        body.errors
    );
}

#[test]
#[tracing::instrument]
async fn deploy_checks_constructor_changes_against_the_last_deployed_constructor(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;
    let env = client
        .update_environment(
            &env.id.0,
            &EnvironmentUpdate {
                current_revision: env.revision,
                name: None,
                compatibility_check: Some(true),
                tool_compatibility_mode: None,
                version_check: None,
                security_overrides: None,
            },
        )
        .await?;

    let mut component = user
        .component(&env.id, "it_agent_counters_release")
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
    let plan = client.get_environment_deployment_plan(&env.id.0).await?;
    let mut current_revision = Some(
        client
            .deploy_environment(
                &env.id.0,
                &empty_deployment_creation(None, plan.deployment_hash, "0.0.1"),
            )
            .await?
            .current_revision,
    );

    assert_incompatible_constructor_change(
        deploy_counters_with_declarations(
            &client,
            &env.id,
            &user.account_email,
            &mut component,
            &mut current_revision,
            "0.0.2",
            |agent_types| retype_counter_id(agent_types),
        )
        .await,
    );

    deploy_counters_with_declarations(
        &client,
        &env.id,
        &user.account_email,
        &mut component,
        &mut current_revision,
        "0.0.3",
        |agent_types| {
            agent_types.retain(|agent_type| agent_type.type_name.0 != "Counter");
            agent_types.push(original_counter.clone());
            let mut appended = counter_constructor(agent_types)[0].clone();
            appended.name = "label".to_string();
            appended.schema = SchemaType::option(SchemaType::string());
            counter_constructor(agent_types).push(appended);
        },
    )
    .await?;

    deploy_counters_with_declarations(
        &client,
        &env.id,
        &user.account_email,
        &mut component,
        &mut current_revision,
        "0.0.4",
        |agent_types| agent_types.retain(|agent_type| agent_type.type_name.0 != "Counter"),
    )
    .await?;

    assert_incompatible_constructor_change(
        deploy_counters_with_declarations(
            &client,
            &env.id,
            &user.account_email,
            &mut component,
            &mut current_revision,
            "0.0.5",
            |agent_types| {
                let mut counter = original_counter.clone();
                let golem_common::schema::InputSchema::Parameters(fields) =
                    &mut counter.constructor.input_schema;
                fields[0].schema = SchemaType::u64();
                agent_types.push(counter);
            },
        )
        .await,
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deploy_warns_about_constructor_changes_when_compatibility_check_disabled(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let mut component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let plan = client.get_environment_deployment_plan(&env.id.0).await?;
    let mut current_revision = Some(
        client
            .deploy_environment(
                &env.id.0,
                &empty_deployment_creation(None, plan.deployment_hash, "0.0.1"),
            )
            .await?
            .current_revision,
    );

    let deployment = deploy_counters_with_declarations(
        &client,
        &env.id,
        &user.account_email,
        &mut component,
        &mut current_revision,
        "0.0.2",
        |agent_types| retype_counter_id(agent_types),
    )
    .await?;
    assert_matches!(
        &deployment.validation_warnings[..],
        [golem_common::model::deploy_validation_warning::DeployValidationWarning::IncompatibleConstructorChange(warning)]
            if warning.agent_type.0 == "Counter" && warning.path == "constructor.fields[0]"
    );

    Ok(())
}
