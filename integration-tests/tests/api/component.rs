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
    RegistryServiceClient, RegistryServiceCreateComponentError, RegistryServiceGetComponentError,
    RegistryServiceGetEnvironmentComponentError, RegistryServiceUpdateComponentError,
};
use golem_common::model::account::AccountEmail;
use golem_common::model::agent::AgentConfigEntryDto;
use golem_common::model::agent::{
    AgentMode, AgentTypeName, DeployedRegisteredAgentType, RegisteredAgentTypeImplementer,
    Snapshotting,
};
use golem_common::model::base64::Base64;
use golem_common::model::card::recipient::RecipientPattern;
use golem_common::model::component::{
    AgentFilePermissions, AgentTypeInitialPermissions, AgentTypeProvisionConfigCreation,
    AgentTypeProvisionConfigUpdate, ComponentCreation, ComponentName, ComponentUpdate,
    PluginGrantSource, PluginInstallation, PluginInstallationAction, PluginInstallationSource,
    PluginInstallationUpdate, PluginPriority, PluginUninstallation,
};
use golem_common::model::environment::EnvironmentUpdate;
use golem_common::model::environment_plugin_grant::EnvironmentPluginGrantCreation;
use golem_common::model::plugin_registration::{
    OplogProcessorPluginSpec, PluginRegistrationCreation, PluginSpecDto,
};
use golem_common::schema::{
    AgentConstructorSchema, AgentMethodSchema, AgentTypeSchema, FieldSource, InputSchema,
    MetadataEnvelope, NamedField, OutputSchema, SchemaGraph, SchemaType, SchemaValue,
};
use golem_schema::Empty;
use golem_service_base::clients::registry::{
    GrpcRegistryService, GrpcRegistryServiceConfig, RegistryService as _,
};
use golem_service_base::storage::blob::fs::FileSystemBlobStorage;
use golem_service_base::storage::blob::{BlobStorageLabelledApi, BlobStorageNamespace};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use pretty_assertions::{assert_eq, assert_matches, assert_ne};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;
use test_r::{inherit_test_dep, test};
use tokio::fs::File;

inherit_test_dep!(EnvBasedTestDependencies);

#[test]
async fn component_upload_deduplication_is_account_scoped(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let owner = deps.user().await?;
    let other = deps.user().await?;
    let (app, first) = owner.app_and_env().await?;
    let second = owner.env(&app.id).await?;
    let (_, separate) = other.app_and_env().await?;
    // Spawned registry and compilation services share this store, not the DSL's fixture store.
    let blob_storage = FileSystemBlobStorage::attach_existing(
        &std::env::temp_dir().join("ittest-local-object-store/golem"),
    )?;
    let blobs = blob_storage.with("component_upload_deduplication", "list");
    let namespace = |account_id| BlobStorageNamespace::ComponentUploads { account_id };
    let root = Path::new("");

    let fresh = owner
        .component(&first.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let owner_namespace = namespace(*owner.account_id());
    let owner_objects = blobs.list_dir(owner_namespace.clone(), root).await?;
    assert_eq!(owner_objects.len(), 1);
    let reused = owner
        .component(&second.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let isolated = other
        .component(&separate.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let separate_namespace = namespace(*other.account_id());
    let separate_objects = blobs.list_dir(separate_namespace.clone(), root).await?;
    assert_eq!(separate_objects.len(), 1);
    assert_eq!(fresh.wasm_hash, isolated.wasm_hash);
    let response_contract = |component| -> anyhow::Result<_> {
        let mut response = serde_json::to_value(component)?;
        let fields = response.as_object_mut().unwrap();
        for field in ["id", "environmentId", "createdAt"] {
            fields.remove(field).unwrap();
        }
        // Provisioning creates fresh card identities and reflection can reorder schema definitions.
        let metadata = fields.get_mut("metadata").unwrap().as_object_mut().unwrap();
        metadata.remove("agentTypes").unwrap();
        let normalize_permissions = |config: &mut serde_json::Value| {
            let permissions = config["initialPermissions"].as_object_mut().unwrap();
            permissions.remove("cardId");
            permissions.remove("createdAt");
        };
        normalize_permissions(metadata.get_mut("componentProvisionConfig").unwrap());
        for config in metadata["agentTypeProvisionConfigs"]
            .as_object_mut()
            .unwrap()
            .values_mut()
        {
            normalize_permissions(config);
        }
        Ok(response)
    };
    assert_eq!(response_contract(&fresh)?, response_contract(&reused)?);

    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while blobs.list_dir(owner_namespace.clone(), root).await?.len() > 1 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(
        blobs.list_dir(owner_namespace.clone(), root).await?,
        owner_objects
    );

    let client = owner.registry_service_client().await;
    let sentinel = serde_json::from_value(json!({"componentName": "probe:collection"}))?;
    client
        .create_component(
            &first.id.0,
            &sentinel,
            vec![0, b'a', b's', b'm', 0x0d, 0, 1, 0],
            None::<Vec<u8>>,
        )
        .await?;
    let sentinel_key = blobs
        .list_dir(owner_namespace.clone(), root)
        .await?
        .into_iter()
        .find(|key| !owner_objects.contains(key))
        .expect("the first environment's unshared upload exists before deletion");
    client
        .delete_environment(&first.id.0, first.revision.into())
        .await?;
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while blobs
            .list_dir(owner_namespace.clone(), root)
            .await?
            .contains(&sentinel_key)
        {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let registry = deps.registry_service();
    let grpc = GrpcRegistryService::new(&GrpcRegistryServiceConfig {
        host: registry.grpc_host().to_string(),
        port: registry.grpc_port(),
        ..Default::default()
    });
    let expected = tokio::fs::read(
        deps.component_directory()
            .join("it_agent_counters_release.wasm"),
    )
    .await?;
    assert_eq!(
        grpc.download_component(reused.id, reused.revision).await?,
        expected
    );
    blob_storage
        .with("component_upload_deduplication", "clear_compiled_cache")
        .delete_dir(
            BlobStorageNamespace::CompilationCache,
            Path::new(&reused.wasm_hash.to_string()),
        )
        .await?;
    let agent = golem_common::agent_key!("Counter", "first-start-after-peer-deletion");
    owner.start_agent(&reused.id, agent.clone()).await?;
    let result = owner
        .invoke_and_await_agent(&reused, &agent, "increment", golem_common::data_value!())
        .await?;
    assert_eq!(result.into_return_value(), Some(SchemaValue::U32(1)));
    assert_eq!(
        blobs.list_dir(owner_namespace.clone(), root).await?,
        owner_objects
    );

    client
        .delete_environment(&second.id.0, second.revision.into())
        .await?;
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !blobs
            .list_dir(owner_namespace.clone(), root)
            .await?
            .is_empty()
        {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(
        blobs.list_dir(separate_namespace, root).await?,
        separate_objects
    );
    Ok(())
}

fn default_agent_type_provision_config_creation(
    account_email: AccountEmail,
) -> AgentTypeProvisionConfigCreation {
    AgentTypeProvisionConfigCreation {
        initial_permissions: AgentTypeInitialPermissions::default_for_recipient(
            RecipientPattern::Account {
                account: account_email,
            },
        ),
        env: BTreeMap::new(),
        config: Vec::new(),
        plugin_installations: Vec::new(),
        files: BTreeMap::new(),
    }
}

#[test]
#[tracing::instrument]
async fn create_and_get_component(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    {
        let fetched_component = client.get_component(&component.id.0).await?;
        assert_eq!(fetched_component, component);
    }

    {
        let fetched_component = client
            .get_environment_component(&env.id.0, &component.component_name.0)
            .await?;
        assert_eq!(fetched_component, component);
    }

    {
        let fetched_components = client.list_environment_components(&env.id.0).await?;
        assert_eq!(fetched_components.values, vec![component]);
    }

    Ok(())
}

#[test]
async fn component_upload_checks_package_layer_digest(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;
    let wasm = vec![0, b'a', b's', b'm', 0x0d, 0, 1, 0]; // Empty Wasm component.
    let package_metadata = json!({
        "source": "./fixture.tar",
        "packageDigest": format!("sha256:{}", "12".repeat(32)),
        "layerDigest": "sha256:24eaf3439a60c96764c4f2c92a0a81b52bd4fe5d5b91f090184a0f6486b1bf29",
    });
    let mut invalid = package_metadata.clone();
    invalid["layerDigest"] = json!(format!("sha256:{}", "34".repeat(32)));
    let bad = serde_json::from_value(json!({
        "componentName": "probe:bad-layer",
        "packageMetadata": invalid,
    }))?;
    let result = client
        .create_component(&env.id.0, &bad, wasm.clone(), None::<Vec<u8>>)
        .await;
    assert_matches!(result, Err(golem_client::Error::Item(
        RegistryServiceCreateComponentError::Error400(body)
    )) if body.errors.iter().any(|error| error.contains("bad-layer") && error.contains("digest")));
    assert!(
        client
            .list_environment_components(&env.id.0)
            .await?
            .values
            .is_empty()
    );

    for (name, metadata) in [
        ("probe:packaged", package_metadata),
        ("probe:local", json!(null)),
    ] {
        let mut request = json!({ "componentName": name });
        if !metadata.is_null() {
            request["packageMetadata"] = metadata.clone();
        }
        let request = serde_json::from_value(request)?;
        let created = client
            .create_component(&env.id.0, &request, wasm.clone(), None::<Vec<u8>>)
            .await?;
        assert_eq!(serde_json::to_value(&created)?["packageMetadata"], metadata);
        let fetched = client.get_component(&created.id.0).await?;
        assert_eq!(serde_json::to_value(&fetched)?["packageMetadata"], metadata);

        if name == "probe:packaged" {
            let revision = json!({ "currentRevision": created.revision });
            let mut invalid_update = revision.clone();
            invalid_update["packageMetadata"] = invalid.clone();
            let result = client
                .update_component(
                    &created.id.0,
                    &serde_json::from_value(invalid_update)?,
                    Some(wasm.clone()),
                    None::<Vec<u8>>,
                )
                .await;
            assert_matches!(result, Err(golem_client::Error::Item(
                RegistryServiceUpdateComponentError::Error400(body)
            )) if body.errors.iter().any(|error| error.contains("packaged") && error.contains("digest")));
            assert_eq!(client.get_component(&created.id.0).await?, fetched);

            let config_only = client
                .update_component(
                    &created.id.0,
                    &serde_json::from_value(revision)?,
                    None::<Vec<u8>>,
                    None::<Vec<u8>>,
                )
                .await?;
            assert_eq!(config_only.package_metadata, fetched.package_metadata);
            let ordinary_upload = client
                .update_component(
                    &created.id.0,
                    &serde_json::from_value(json!({ "currentRevision": config_only.revision }))?,
                    Some(wasm.clone()),
                    None::<Vec<u8>>,
                )
                .await?;
            assert!(ordinary_upload.package_metadata.is_none());
        }
    }
    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_component(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_agent_update_v1_release")
        .store()
        .await?;
    let updated_component = user
        .update_component_with(
            &component.id,
            component.revision,
            Some("it_agent_update_v2_release"),
            None,
            Vec::new(),
        )
        .await?;

    assert_eq!(updated_component.id, component.id);
    assert_ne!(updated_component.wasm_hash, component.wasm_hash);

    {
        let fetched_component = client.get_component(&component.id.0).await?;
        assert_eq!(fetched_component, updated_component);
    }

    {
        let fetched_component = client
            .get_environment_component(&env.id.0, &component.component_name.0)
            .await?;
        assert_eq!(fetched_component, updated_component);
    }

    {
        let fetched_components = client.list_environment_components(&env.id.0).await?;
        assert_eq!(fetched_components.values, vec![updated_component]);
    }
    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_config_vars(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_agent_update_v1_release")
        .with_agent_config(
            "CounterAgent",
            vec![AgentConfigEntryDto {
                path: vec!["var1".to_string()],
                value: serde_json::Value::String("value1".to_string()).into(),
            }],
        )
        .store()
        .await?;

    assert_eq!(
        component
            .metadata
            .agent_type_provision_configs
            .get(&AgentTypeName("CounterAgent".to_string()))
            .map(|config| config.config.as_slice())
            .unwrap_or_default()
            .iter()
            .map(|e| (e.path.clone(), e.value.value().clone()))
            .collect::<Vec<_>>(),
        vec![(
            vec!["var1".to_string()],
            SchemaValue::String("value1".to_string())
        )]
    );

    let updated_component = user
        .update_component_with(
            &component.id,
            component.revision,
            None,
            Some(BTreeMap::from([(
                AgentTypeName("CounterAgent".to_string()),
                AgentTypeProvisionConfigUpdate {
                    config: Some(vec![
                        AgentConfigEntryDto {
                            path: vec!["var1".to_string()],
                            value: serde_json::Value::String("value11".to_string()).into(),
                        },
                        AgentConfigEntryDto {
                            path: vec!["var2".to_string()],
                            value: serde_json::Value::String("value2".to_string()).into(),
                        },
                    ]),
                    ..Default::default()
                },
            )])),
            Vec::new(),
        )
        .await?;

    assert_eq!(
        updated_component
            .metadata
            .agent_type_provision_configs
            .get(&AgentTypeName("CounterAgent".to_string()))
            .map(|config| config.config.as_slice())
            .unwrap_or_default()
            .iter()
            .map(|e| (e.path.clone(), e.value.value().clone()))
            .collect::<Vec<_>>(),
        vec![
            (
                vec!["var1".to_string()],
                SchemaValue::String("value11".to_string())
            ),
            (
                vec!["var2".to_string()],
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::String("value2".to_string())))
                }
            )
        ]
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn component_update_removes_provision_configs_for_removed_agent_types(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_agent_update_v1_release")
        .with_agent_config(
            "CounterAgent",
            vec![AgentConfigEntryDto {
                path: vec!["var1".to_string()],
                value: serde_json::Value::String("value1".to_string()).into(),
            }],
        )
        .store()
        .await?;

    assert!(
        component
            .metadata
            .agent_type_provision_configs
            .contains_key(&AgentTypeName("CounterAgent".to_string()))
    );

    let mut other_agent = component.metadata.agent_types[0].declaration.clone();
    other_agent.type_name = AgentTypeName("OtherAgent".to_string());
    other_agent.description = "Constructs the agent OtherAgent".to_string();

    let updated_component = client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                package_metadata: None,
                current_revision: component.revision,
                config_schema: None,
                component_provision_config: None,
                agent_types: Some(vec![other_agent]),
                agent_type_provision_config_updates: Some(BTreeMap::from([(
                    AgentTypeName("OtherAgent".to_string()),
                    AgentTypeProvisionConfigUpdate {
                        initial_permissions: Some(
                            AgentTypeInitialPermissions::default_for_recipient(
                                RecipientPattern::Account {
                                    account: user.account_email.clone(),
                                },
                            ),
                        ),
                        ..Default::default()
                    },
                )])),
                tools: None,
                tool_middlewares: None,
                tool_middleware_provision_config_updates: None,
                tool_deployment_config_updates: None,
                allow_incompatible_config: false,
            },
            None::<File>,
            None::<File>,
        )
        .await?;

    assert_eq!(
        updated_component
            .metadata
            .agent_types
            .iter()
            .map(|agent_type| agent_type.declaration.type_name.0.as_str())
            .collect::<Vec<_>>(),
        vec!["OtherAgent"]
    );
    assert!(
        updated_component
            .metadata
            .agent_type_provision_configs
            .contains_key(&AgentTypeName("OtherAgent".to_string()))
    );
    assert!(
        !updated_component
            .metadata
            .agent_type_provision_configs
            .contains_key(&AgentTypeName("CounterAgent".to_string()))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn component_update_rejects_new_agent_type_without_initial_permissions(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_agent_update_v1_release")
        .store()
        .await?;

    let mut new_agent = component.metadata.agent_types[0].declaration.clone();
    new_agent.type_name = AgentTypeName("OtherAgent".to_string());
    new_agent.description = "Constructs the agent OtherAgent".to_string();

    let result = client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                package_metadata: None,
                current_revision: component.revision,
                config_schema: None,
                component_provision_config: None,
                agent_types: Some(vec![
                    component.metadata.agent_types[0].declaration.clone(),
                    new_agent,
                ]),
                agent_type_provision_config_updates: Some(BTreeMap::from([(
                    AgentTypeName("OtherAgent".to_string()),
                    AgentTypeProvisionConfigUpdate::default(),
                )])),
                tools: None,
                tool_middlewares: None,
                tool_middleware_provision_config_updates: None,
                tool_deployment_config_updates: None,
                allow_incompatible_config: false,
            },
            None::<File>,
            None::<File>,
        )
        .await;

    let Err(golem_client::Error::Item(RegistryServiceUpdateComponentError::Error400(error))) =
        result
    else {
        panic!("expected NEW_AGENT_TYPE_MISSING_INITIAL_PERMISSIONS error")
    };
    assert_eq!(error.code, "NEW_AGENT_TYPE_MISSING_INITIAL_PERMISSIONS");

    Ok(())
}

#[test]
#[tracing::instrument]
async fn component_update_preserves_existing_provision_config_when_omitted(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_agent_update_v1_release")
        .with_agent_config(
            "CounterAgent",
            vec![AgentConfigEntryDto {
                path: vec!["var1".to_string()],
                value: serde_json::Value::String("value1".to_string()).into(),
            }],
        )
        .store()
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
                    AgentTypeName("CounterAgent".to_string()),
                    AgentTypeProvisionConfigUpdate {
                        env: Some(BTreeMap::from([(
                            "updated-env".to_string(),
                            "updated-value".to_string(),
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
            None::<File>,
            None::<File>,
        )
        .await?;

    assert_eq!(
        updated_component
            .metadata
            .agent_type_provision_configs
            .get(&AgentTypeName("CounterAgent".to_string()))
            .map(|config| config.config.as_slice())
            .unwrap_or_default()
            .iter()
            .map(|e| (e.path.clone(), e.value.value().clone()))
            .collect::<Vec<_>>(),
        vec![(
            vec!["var1".to_string()],
            SchemaValue::String("value1".to_string())
        )]
    );
    assert_eq!(
        updated_component
            .metadata
            .agent_type_provision_configs
            .get(&AgentTypeName("CounterAgent".to_string()))
            .map(|config| &config.env)
            .cloned()
            .unwrap_or_default(),
        BTreeMap::from([("updated-env".to_string(), "updated-value".to_string())])
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn component_update_with_wrong_revision_is_rejected(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_agent_update_v1_release")
        .store()
        .await?;
    let result = client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                package_metadata: None,
                current_revision: component.revision.next()?,
                config_schema: None,
                component_provision_config: None,
                agent_types: None,
                agent_type_provision_config_updates: None,
                tools: None,
                tool_middlewares: None,
                tool_middleware_provision_config_updates: None,
                tool_deployment_config_updates: None,
                allow_incompatible_config: false,
            },
            None::<File>,
            None::<File>,
        )
        .await;

    assert!(matches!(
        result,
        Err(golem_client::Error::Item(
            RegistryServiceUpdateComponentError::Error409(_)
        ))
    ));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn component_update_rejects_reset_override_when_compatibility_check_enabled(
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

    let component = user
        .component(&env.id, "it_agent_update_v1_release")
        .store()
        .await?;

    let result = client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                package_metadata: None,
                current_revision: component.revision,
                config_schema: None,
                component_provision_config: None,
                agent_types: None,
                agent_type_provision_config_updates: None,
                tools: None,
                tool_middlewares: None,
                tool_middleware_provision_config_updates: None,
                tool_deployment_config_updates: None,
                allow_incompatible_config: true,
            },
            None::<File>,
            None::<File>,
        )
        .await;

    assert!(matches!(
        result,
        Err(golem_client::Error::Item(
            RegistryServiceUpdateComponentError::Error409(_)
        ))
    ));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn component_update_allows_reset_override_when_compatibility_check_disabled(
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

    let component = user
        .component(&env.id, "it_agent_update_v1_release")
        .store()
        .await?;

    let updated = client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                package_metadata: None,
                current_revision: component.revision,
                config_schema: None,
                component_provision_config: None,
                agent_types: None,
                agent_type_provision_config_updates: None,
                tools: None,
                tool_middlewares: None,
                tool_middleware_provision_config_updates: None,
                tool_deployment_config_updates: None,
                allow_incompatible_config: true,
            },
            None::<File>,
            None::<File>,
        )
        .await?;

    assert_eq!(updated.id, component.id);
    assert_ne!(updated.revision, component.revision);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn delete_component(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_agent_update_v1_release")
        .store()
        .await?;
    client
        .delete_component(&component.id.0, component.revision.into())
        .await?;

    {
        let result = client.get_component(&component.id.0).await;
        assert!(matches!(
            result,
            Err(golem_client::Error::Item(
                RegistryServiceGetComponentError::Error404(_)
            ))
        ));
    }

    {
        let result = client
            .get_environment_component(&env.id.0, &component.component_name.0)
            .await;
        assert!(matches!(
            result,
            Err(golem_client::Error::Item(
                RegistryServiceGetEnvironmentComponentError::Error404(_)
            ))
        ));
    }

    {
        let fetched_components = client.list_environment_components(&env.id.0).await?;
        assert_eq!(fetched_components.values, vec![]);
    }
    Ok(())
}

#[test]
#[tracing::instrument]
async fn create_component_with_plugins_and_update_installations(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let oplog_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    let oplog_plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "test-oplog-plugin".to_string(),
                version: "1.0.0".to_string(),
                description: "description".to_string(),
                icon: Base64(Vec::new()),
                homepage: "https://golem.cloud".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: oplog_component.id,
                    component_revision: oplog_component.revision,
                }),
            },
        )
        .await?;

    let oplog_plugin_grant = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: oplog_plugin.id,
            },
        )
        .await?;

    let plugin_parameters = BTreeMap::from_iter(vec![("foo".to_string(), "bar".to_string())]);

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .with_parametrized_plugin(
            "Repository",
            &oplog_plugin_grant.id,
            0,
            plugin_parameters.clone(),
        )
        .store()
        .await?;

    let all_plugins = component
        .metadata
        .agent_type_provision_configs
        .get(&AgentTypeName("Repository".to_string()))
        .map(|config| config.plugins.as_slice())
        .unwrap_or_default();
    assert_eq!(all_plugins.len(), 1);

    let installed_plugin = &all_plugins[0];
    assert_eq!(installed_plugin.priority.0, 0);
    assert_eq!(installed_plugin.parameters, plugin_parameters);

    // update priority of plugin
    let component_v2 = client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                package_metadata: None,
                current_revision: component.revision,
                config_schema: None,
                component_provision_config: None,
                agent_types: None,
                agent_type_provision_config_updates: Some(BTreeMap::from([(
                    AgentTypeName("Repository".to_string()),
                    AgentTypeProvisionConfigUpdate {
                        plugin_updates: vec![PluginInstallationAction::Update(
                            PluginInstallationUpdate {
                                installation_name: installed_plugin.installation_name.clone(),
                                refresh_component: false,
                                new_priority: Some(PluginPriority(1)),
                                new_parameters: None,
                            },
                        )],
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

    let all_plugins_v2 = component_v2
        .metadata
        .agent_type_provision_configs
        .get(&AgentTypeName("Repository".to_string()))
        .map(|config| config.plugins.as_slice())
        .unwrap_or_default();
    assert_eq!(all_plugins_v2.len(), 1);

    let installed_plugin = &all_plugins_v2[0];
    assert_eq!(installed_plugin.priority.0, 1);
    assert_eq!(installed_plugin.parameters, plugin_parameters);

    // uninstall plugin
    let component_v3 = client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                package_metadata: None,
                current_revision: component_v2.revision,
                config_schema: None,
                component_provision_config: None,
                agent_types: None,
                agent_type_provision_config_updates: Some(BTreeMap::from([(
                    AgentTypeName("Repository".to_string()),
                    AgentTypeProvisionConfigUpdate {
                        plugin_updates: vec![PluginInstallationAction::Uninstall(
                            PluginUninstallation {
                                installation_name: installed_plugin.installation_name.clone(),
                            },
                        )],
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

    let all_plugins_v3 = component_v3
        .metadata
        .agent_type_provision_configs
        .get(&AgentTypeName("Repository".to_string()))
        .map(|config| config.plugins.as_slice())
        .unwrap_or_default();
    assert_eq!(all_plugins_v3.len(), 0);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_component_with_plugin(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let oplog_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    let oplog_plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "test-oplog-plugin".to_string(),
                version: "1.0.0".to_string(),
                description: "description".to_string(),
                icon: Base64(Vec::new()),
                homepage: "https://golem.cloud".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: oplog_component.id,
                    component_revision: oplog_component.revision,
                }),
            },
        )
        .await?;

    let oplog_plugin_grant = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: oplog_plugin.id,
            },
        )
        .await?;

    let plugin_parameters = BTreeMap::from_iter(vec![("foo".to_string(), "bar".to_string())]);

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .store()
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
                    AgentTypeName("Repository".to_string()),
                    AgentTypeProvisionConfigUpdate {
                        plugin_updates: vec![PluginInstallationAction::Install(
                            PluginInstallation {
                                installation_name: "processor".to_string(),
                                source: PluginInstallationSource::Grant(PluginGrantSource {
                                    environment_plugin_grant_id: oplog_plugin_grant.id,
                                }),
                                priority: PluginPriority(0),
                                parameters: plugin_parameters.clone(),
                            },
                        )],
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

    let all_updated_plugins = updated_component
        .metadata
        .agent_type_provision_configs
        .get(&AgentTypeName("Repository".to_string()))
        .map(|config| config.plugins.as_slice())
        .unwrap_or_default();
    assert_eq!(all_updated_plugins.len(), 1);

    {
        let installed_plugin = &all_updated_plugins[0];
        assert_eq!(installed_plugin.priority.0, 0);
        assert_eq!(installed_plugin.parameters, plugin_parameters);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn create_component_with_ifs_files(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_initial_file_system_release")
        .add_rw_file(
            "FileReadWrite",
            "/bar/baz.txt",
            &deps
                .component_directory()
                .join("initial-file-system/files/archive.zip")
                .to_string_lossy(),
        )?
        .store()
        .await?;

    let all_files = component
        .metadata
        .agent_type_provision_configs
        .get(&AgentTypeName("FileReadWrite".to_string()))
        .map(|config| config.files.as_slice())
        .unwrap_or_default();

    assert_eq!(all_files.len(), 1);
    assert_eq!(
        all_files
            .iter()
            .filter(|cf| cf.permissions == AgentFilePermissions::ReadWrite)
            .count(),
        1
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn component_recreation(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_agent_update_v1_release")
        .store()
        .await?;
    client
        .delete_component(&component.id.0, component.revision.into())
        .await?;

    let recreated_component = user
        .component(&env.id, "it_agent_update_v1_release")
        .store()
        .await?;
    assert_eq!(recreated_component.id, component.id);
    assert_eq!(
        recreated_component.revision,
        component.revision.next()?.next()?
    );

    client
        .delete_component(&component.id.0, recreated_component.revision.into())
        .await?;

    Ok(())
}

#[test]
#[tracing::instrument]
async fn list_agent_types(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = deps.registry_service().client(&user.token).await;
    let (_, env) = user.app_and_env().await?;

    let agent_type_schema = AgentTypeSchema {
        kind: golem_common::schema::agent::AgentTypeKind::Regular,
        type_name: AgentTypeName("CounterAgent".to_string()),
        description: "".to_string(),
        source_language: String::new(),
        schema: SchemaGraph::empty(),
        constructor: AgentConstructorSchema {
            name: None,
            description: "".to_string(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![NamedField {
                name: "name".to_string(),
                source: FieldSource::default(),
                schema: SchemaType::string(),
                metadata: MetadataEnvelope::default(),
            }]),
        },
        methods: vec![AgentMethodSchema {
            name: "increment".to_string(),
            description: "".to_string(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
            output_schema: OutputSchema::Single(Box::new(SchemaType::u32())),
            http_endpoint: Vec::new(),
            read_only: None,
        }],
        dependencies: vec![],
        mode: AgentMode::Durable,
        serial: true,
        http_mount: None,
        snapshotting: Snapshotting::Disabled(Empty {}),
        config: Vec::new(),
        a2a: None,
    };

    let component = client
        .create_component(
            &env.id.0,
            &ComponentCreation {
                package_metadata: None,
                component_name: ComponentName("it:agent-counters".to_string()),
                config_schema: Default::default(),
                component_provision_config: Default::default(),
                agent_types: vec![agent_type_schema.clone()],
                agent_type_provision_configs: std::collections::BTreeMap::from([(
                    agent_type_schema.type_name.clone(),
                    default_agent_type_provision_config_creation(user.account_email.clone()),
                )]),
                tools: Vec::new(),
                tool_middlewares: Vec::new(),
                tool_middleware_provision_configs: BTreeMap::new(),
                tool_deployment_configs: BTreeMap::new(),
            },
            tokio::fs::File::open(
                deps.component_directory()
                    .join("it_agent_counters_release.wasm"),
            )
            .await?,
            None::<Vec<u8>>,
        )
        .await?;

    assert_eq!(
        component
            .metadata
            .agent_types
            .iter()
            .map(|agent_type| &agent_type.declaration)
            .collect::<Vec<_>>(),
        vec![&agent_type_schema]
    );

    let deployment = user.deploy_environment(env.id).await?;

    let agent_types = client
        .list_deployment_agent_types(&env.id.0, deployment.revision.into())
        .await?;

    assert_eq!(
        agent_types.values,
        vec![DeployedRegisteredAgentType {
            type_id: agent_types.values[0].type_id,
            agent_type: agent_type_schema.clone(),
            implemented_by: RegisteredAgentTypeImplementer {
                component_id: component.id,
                component_revision: component.revision,
                component_name: component.component_name.0.clone(),
                account_id: component.account_id,
                account_email: user.account_email.clone(),
            },
            webhook_prefix_authority_and_path: None
        }]
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn create_component_with_duplicate_plugin_priorities_fails(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let oplog_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    let plugin_1 = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "plugin-1".to_string(),
                version: "1.0.0".to_string(),
                description: "".to_string(),
                icon: Base64(Vec::new()),
                homepage: "".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: oplog_component.id,
                    component_revision: oplog_component.revision,
                }),
            },
        )
        .await?;

    let plugin_2 = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "plugin-2".to_string(),
                version: "1.0.0".to_string(),
                description: "".to_string(),
                icon: Base64(Vec::new()),
                homepage: "".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: oplog_component.id,
                    component_revision: oplog_component.revision,
                }),
            },
        )
        .await?;

    let grant_1 = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin_1.id,
            },
        )
        .await?;

    let grant_2 = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin_2.id,
            },
        )
        .await?;

    let result = client
        .create_component(
            &env.id.0,
            &ComponentCreation {
                package_metadata: None,
                component_name: ComponentName("duplicate-priority".to_string()),
                config_schema: Default::default(),
                component_provision_config: Default::default(),
                agent_types: Vec::new(),
                agent_type_provision_configs: std::collections::BTreeMap::from([(
                    "Repository".to_string(),
                    AgentTypeProvisionConfigCreation {
                        initial_permissions: AgentTypeInitialPermissions::default_for_recipient(
                            RecipientPattern::Any,
                        ),
                        plugin_installations: vec![
                            PluginInstallation {
                                installation_name: "processor".to_string(),
                                source: PluginInstallationSource::Grant(PluginGrantSource {
                                    environment_plugin_grant_id: grant_1.id,
                                }),
                                priority: PluginPriority(0),
                                parameters: BTreeMap::new(),
                            },
                            PluginInstallation {
                                installation_name: "other-processor".to_string(),
                                source: PluginInstallationSource::Grant(PluginGrantSource {
                                    environment_plugin_grant_id: grant_2.id,
                                }),
                                priority: PluginPriority(0),
                                parameters: BTreeMap::new(),
                            },
                        ],
                        env: BTreeMap::new(),
                        config: Vec::new(),
                        files: BTreeMap::new(),
                    },
                )])
                .into_iter()
                .map(|(k, v)| (AgentTypeName(k), v))
                .collect(),
                tools: Vec::new(),
                tool_middlewares: Vec::new(),
                tool_middleware_provision_configs: BTreeMap::new(),
                tool_deployment_configs: BTreeMap::new(),
            },
            tokio::fs::File::open(
                deps.component_directory()
                    .join("it_agent_counters_release.wasm"),
            )
            .await?,
            None::<Vec<u8>>,
        )
        .await;

    assert_matches!(
        result,
        Err(golem_client::Error::Item(
            RegistryServiceCreateComponentError::Error400(_)
        ))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn create_component_with_duplicate_plugin_installation_names_fails(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let oplog_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    let plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "plugin".to_string(),
                version: "1.0.0".to_string(),
                description: "".to_string(),
                icon: Base64(Vec::new()),
                homepage: "".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: oplog_component.id,
                    component_revision: oplog_component.revision,
                }),
            },
        )
        .await?;

    let grant = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin.id,
            },
        )
        .await?;

    let result = client
        .create_component(
            &env.id.0,
            &ComponentCreation {
                package_metadata: None,
                component_name: ComponentName("duplicate-grant".to_string()),
                config_schema: Default::default(),
                component_provision_config: Default::default(),
                agent_types: Vec::new(),
                agent_type_provision_configs: std::collections::BTreeMap::from([(
                    "Repository".to_string(),
                    AgentTypeProvisionConfigCreation {
                        initial_permissions: AgentTypeInitialPermissions::default_for_recipient(
                            RecipientPattern::Any,
                        ),
                        plugin_installations: vec![
                            PluginInstallation {
                                installation_name: "processor".to_string(),
                                source: PluginInstallationSource::Grant(PluginGrantSource {
                                    environment_plugin_grant_id: grant.id,
                                }),
                                priority: PluginPriority(0),
                                parameters: BTreeMap::new(),
                            },
                            PluginInstallation {
                                installation_name: "processor".to_string(),
                                source: PluginInstallationSource::Grant(PluginGrantSource {
                                    environment_plugin_grant_id: grant.id,
                                }),
                                priority: PluginPriority(1),
                                parameters: BTreeMap::new(),
                            },
                        ],
                        env: BTreeMap::new(),
                        config: Vec::new(),
                        files: BTreeMap::new(),
                    },
                )])
                .into_iter()
                .map(|(k, v)| (AgentTypeName(k), v))
                .collect(),
                tools: Vec::new(),
                tool_middlewares: Vec::new(),
                tool_middleware_provision_configs: BTreeMap::new(),
                tool_deployment_configs: BTreeMap::new(),
            },
            tokio::fs::File::open(
                deps.component_directory()
                    .join("it_agent_counters_release.wasm"),
            )
            .await?,
            None::<Vec<u8>>,
        )
        .await;

    assert_matches!(
        result,
        Err(golem_client::Error::Item(
            RegistryServiceCreateComponentError::Error400(_)
        ))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_component_with_duplicate_plugin_priorities_fails(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let oplog_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    let plugin_1 = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "plugin-1".to_string(),
                version: "1.0.0".to_string(),
                description: "".to_string(),
                icon: Base64(Vec::new()),
                homepage: "".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: oplog_component.id,
                    component_revision: oplog_component.revision,
                }),
            },
        )
        .await?;

    let plugin_2 = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "plugin-2".to_string(),
                version: "1.0.0".to_string(),
                description: "".to_string(),
                icon: Base64(Vec::new()),
                homepage: "".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: oplog_component.id,
                    component_revision: oplog_component.revision,
                }),
            },
        )
        .await?;

    let grant_1 = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin_1.id,
            },
        )
        .await?;

    let grant_2 = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin_2.id,
            },
        )
        .await?;

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .store()
        .await?;

    let result = client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                package_metadata: None,
                current_revision: component.revision,
                config_schema: None,
                component_provision_config: None,
                agent_types: None,
                agent_type_provision_config_updates: Some(BTreeMap::from([(
                    AgentTypeName("Repository".to_string()),
                    AgentTypeProvisionConfigUpdate {
                        plugin_updates: vec![
                            PluginInstallationAction::Install(PluginInstallation {
                                installation_name: "processor".to_string(),
                                source: PluginInstallationSource::Grant(PluginGrantSource {
                                    environment_plugin_grant_id: grant_1.id,
                                }),
                                priority: PluginPriority(0),
                                parameters: BTreeMap::new(),
                            }),
                            PluginInstallationAction::Install(PluginInstallation {
                                installation_name: "other-processor".to_string(),
                                source: PluginInstallationSource::Grant(PluginGrantSource {
                                    environment_plugin_grant_id: grant_2.id,
                                }),
                                priority: PluginPriority(0),
                                parameters: BTreeMap::new(),
                            }),
                        ],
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
        .await;

    assert!(matches!(
        result,
        Err(golem_client::Error::Item(
            RegistryServiceUpdateComponentError::Error409(_)
        ))
    ));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_component_with_duplicate_plugin_installation_names_fails(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let oplog_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    let plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "plugin".to_string(),
                version: "1.0.0".to_string(),
                description: "".to_string(),
                icon: Base64(Vec::new()),
                homepage: "".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: oplog_component.id,
                    component_revision: oplog_component.revision,
                }),
            },
        )
        .await?;

    let grant = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin.id,
            },
        )
        .await?;

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .store()
        .await?;

    let result = client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                package_metadata: None,
                current_revision: component.revision,
                config_schema: None,
                component_provision_config: None,
                agent_types: None,
                agent_type_provision_config_updates: Some(BTreeMap::from([(
                    AgentTypeName("Repository".to_string()),
                    AgentTypeProvisionConfigUpdate {
                        plugin_updates: vec![
                            PluginInstallationAction::Install(PluginInstallation {
                                installation_name: "processor".to_string(),
                                source: PluginInstallationSource::Grant(PluginGrantSource {
                                    environment_plugin_grant_id: grant.id,
                                }),
                                priority: PluginPriority(0),
                                parameters: BTreeMap::new(),
                            }),
                            PluginInstallationAction::Install(PluginInstallation {
                                installation_name: "processor".to_string(),
                                source: PluginInstallationSource::Grant(PluginGrantSource {
                                    environment_plugin_grant_id: grant.id,
                                }),
                                priority: PluginPriority(1),
                                parameters: BTreeMap::new(),
                            }),
                        ],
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
        .await;

    assert!(matches!(
        result,
        Err(golem_client::Error::Item(
            RegistryServiceUpdateComponentError::Error409(_)
        ))
    ));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn create_with_agent_config(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let (_, env) = user.app_and_env().await?;

    user.component(&env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .with_agent_config(
            "ConfigAgent",
            vec![
                AgentConfigEntryDto {
                    path: vec!["foo".to_string()],
                    value: json!(1).into(),
                },
                AgentConfigEntryDto {
                    path: vec!["nested".to_string(), "a".to_string()],
                    value: json!(true).into(),
                },
            ],
        )
        .store()
        .await?;

    Ok(())
}

#[test]
#[tracing::instrument]
async fn agent_config_with_invalid_type_fails_with_400(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let (_, env) = user.app_and_env().await?;

    let result = user
        .component(&env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .with_agent_config(
            "ConfigAgent",
            vec![AgentConfigEntryDto {
                path: vec!["foo".to_string()],
                value: json!(true).into(),
            }],
        )
        .store()
        .await;

    let Err(error) = result else {
        panic!("expected failed request")
    };

    let downcasted: golem_client::Error<RegistryServiceCreateComponentError> =
        error.downcast().unwrap();

    assert_matches!(
        downcasted,
        golem_client::Error::Item(RegistryServiceCreateComponentError::Error400(_))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn agent_config_with_undeclared_path_fails_with_409(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let (_, env) = user.app_and_env().await?;

    let result = user
        .component(&env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .with_agent_config(
            "ConfigAgent",
            vec![AgentConfigEntryDto {
                path: vec!["undeclared".to_string()],
                value: json!(true).into(),
            }],
        )
        .store()
        .await;

    let Err(error) = result else {
        panic!("expected failed request")
    };

    let downcasted: golem_client::Error<RegistryServiceCreateComponentError> =
        error.downcast().unwrap();

    assert_matches!(
        downcasted,
        golem_client::Error::Item(RegistryServiceCreateComponentError::Error409(_))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn add_new_agent_config_entry_during_update(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .with_agent_config(
            "ConfigAgent",
            vec![AgentConfigEntryDto {
                path: vec!["foo".to_string()],
                value: json!(1).into(),
            }],
        )
        .store()
        .await?;

    user.update_component_with(
        &component.id,
        component.revision,
        None,
        Some(BTreeMap::from([(
            AgentTypeName("ConfigAgent".to_string()),
            AgentTypeProvisionConfigUpdate {
                config: Some(vec![
                    AgentConfigEntryDto {
                        path: vec!["foo".to_string()],
                        value: json!(2).into(),
                    },
                    AgentConfigEntryDto {
                        path: vec!["bar".to_string()],
                        value: json!("value").into(),
                    },
                ]),
                ..Default::default()
            },
        )])),
        Vec::new(),
    )
    .await?;

    Ok(())
}

#[test]
#[tracing::instrument]
async fn updating_agent_with_invalid_config_entry_fails_with_409(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .with_agent_config(
            "ConfigAgent",
            vec![AgentConfigEntryDto {
                path: vec!["foo".to_string()],
                value: json!(1).into(),
            }],
        )
        .store()
        .await?;

    let result = user
        .update_component_with(
            &component.id,
            component.revision,
            None,
            Some(BTreeMap::from([(
                AgentTypeName("ConfigAgent".to_string()),
                AgentTypeProvisionConfigUpdate {
                    config: Some(vec![
                        AgentConfigEntryDto {
                            path: vec!["foo".to_string()],
                            value: json!(2).into(),
                        },
                        AgentConfigEntryDto {
                            path: vec!["bar".to_string()],
                            value: json!(1).into(),
                        },
                    ]),
                    ..Default::default()
                },
            )])),
            Vec::new(),
        )
        .await;

    let Err(error) = result else {
        panic!("expected failed request")
    };

    let downcasted: golem_client::Error<RegistryServiceUpdateComponentError> =
        error.downcast().unwrap();

    assert_matches!(
        downcasted,
        golem_client::Error::Item(RegistryServiceUpdateComponentError::Error400(_))
    );

    Ok(())
}
