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

use crate::audit_staging::AuditStaging;
use golem_client::api::{
    RegistryServiceClient, RegistryServiceClientLive, RegistryServiceCreateComponentError,
    RegistryServiceUpdateComponentError,
};
use golem_common::model::account::AccountEmail;
use golem_common::model::agent::{
    AgentMode, AgentTypeName, DeployedRegisteredAgentType, RegisteredAgentTypeImplementer,
    Snapshotting,
};
use golem_common::model::api::error_code;
use golem_common::model::authority::CatalogOperation;
use golem_common::model::base64::Base64;
use golem_common::model::card::recipient::RecipientPattern;
use golem_common::model::component::{
    AgentFilePermissions, AgentTypeInitialPermissions, AgentTypeProvisionConfigCreation,
    AgentTypeProvisionConfigUpdate, ComponentCreation, ComponentDto, ComponentName,
    ComponentProvisionConfigCreation, ComponentUpdate, PluginComponentSource, PluginGrantSource,
    PluginInstallation, PluginInstallationAction, PluginInstallationSource,
    PluginInstallationUpdate, PluginPriority, PluginUninstallation,
};
use golem_common::model::component_metadata::{AgentTypeProvisionConfig, ConfigBindingSource};
use golem_common::model::diff::Hashable;
use golem_common::model::environment::Environment;
use golem_common::model::environment_plugin_grant::EnvironmentPluginGrantCreation;
use golem_common::model::plugin_registration::{
    OplogProcessorPluginSpec, PluginRegistrationCreation, PluginSpecDto,
};
use golem_common::schema::{
    AgentConstructorSchema, AgentMethodSchema, AgentTypeSchema, FieldSource, InputSchema,
    MetadataEnvelope, NamedField, OutputSchema, SchemaGraph, SchemaType, SchemaValue, SecretSpec,
};
use golem_common::{agent_key, data_value};
use golem_component_host::extraction::extract_component_metadata;
use golem_schema::Empty;
use golem_service_base::clients::registry::RegistryService as _;
use golem_service_base::storage::blob::fs::FileSystemBlobStorage;
use golem_service_base::storage::blob::{
    BlobStorageLabelledApi, BlobStorageNamespace, LabelledBlobStorage,
};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, component_update, poll_until, within};
use integration_tests::api_error::{assert_api_error, assert_api_status};
use integration_tests::registry::{ManualDeployEnv, config_binding, config_entry, grpc_registry};
use pretty_assertions::{assert_eq, assert_ne};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use test_r::{inherit_test_dep, test};
use tokio::fs::File;

inherit_test_dep!(EnvBasedTestDependencies);

/// The smallest valid Wasm component: the magic number and the component-model layer version.
const EMPTY_COMPONENT_WASM: [u8; 8] = [0, b'a', b's', b'm', 0x0d, 0, 1, 0];
/// How long the registry may take to collect unreferenced component uploads.
const BLOB_COLLECTION_TIMEOUT: Duration = Duration::from_secs(30);
const BLOB_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Three environments: two of one owner in one application, and one of another user.
struct UploadDedup {
    owner: TestUserContext<EnvBasedTestDependencies>,
    other: TestUserContext<EnvBasedTestDependencies>,
    first: Environment,
    second: Environment,
    separate: Environment,
    /// The store that the spawned registry and compilation services share; not the DSL's
    /// fixture store.
    blob_storage: FileSystemBlobStorage,
}

/// The uploads that [`store_deduplicated_uploads`] leaves behind.
struct StoredUploads {
    reused: ComponentDto,
    owner_objects: Vec<PathBuf>,
    separate_objects: Vec<PathBuf>,
}

impl UploadDedup {
    async fn new(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let owner = deps.user().await?;
        let other = deps.user().await?;
        let (app, first) = owner.app_and_env().await?;
        let second = owner.env(&app.id).await?;
        let (_, separate) = other.app_and_env().await?;
        let blob_storage = FileSystemBlobStorage::attach_existing(
            &std::env::temp_dir().join("ittest-local-object-store/golem"),
        )?;
        Ok(Self {
            owner,
            other,
            first,
            second,
            separate,
            blob_storage,
        })
    }

    fn blobs(&self) -> LabelledBlobStorage<'_, FileSystemBlobStorage> {
        self.blob_storage
            .with("component_upload_deduplication", "list")
    }

    fn owner_namespace(&self) -> BlobStorageNamespace {
        BlobStorageNamespace::ComponentUploads {
            account_id: *self.owner.account_id(),
        }
    }

    fn separate_namespace(&self) -> BlobStorageNamespace {
        BlobStorageNamespace::ComponentUploads {
            account_id: *self.other.account_id(),
        }
    }

    async fn list(&self, namespace: BlobStorageNamespace) -> anyhow::Result<Vec<PathBuf>> {
        self.blobs().list_dir(namespace, Path::new("")).await
    }

    /// Lists the owner's uploads every [`BLOB_POLL_INTERVAL`] until `done` accepts them, for
    /// at most [`BLOB_COLLECTION_TIMEOUT`]. The timeout also cancels a listing that hangs.
    async fn wait_for_owner_blobs(
        &self,
        what: &str,
        done: impl Fn(&[PathBuf]) -> bool,
    ) -> anyhow::Result<()> {
        within(
            BLOB_COLLECTION_TIMEOUT,
            what,
            poll_until(
                BLOB_COLLECTION_TIMEOUT,
                BLOB_POLL_INTERVAL,
                what,
                || async {
                    let keys = self.list(self.owner_namespace()).await?;
                    Ok(if done(&keys) {
                        Ok(())
                    } else {
                        Err(format!("{keys:?}"))
                    })
                },
            ),
        )
        .await?
    }
}

/// The JSON of a stored component without the fields that differ between two stores of the same
/// upload.
fn upload_response_contract(component: &ComponentDto) -> anyhow::Result<serde_json::Value> {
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
}

#[test]
async fn component_upload_deduplication_is_account_scoped(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = UploadDedup::new(deps).await?;

    let uploads = store_deduplicated_uploads(&fixture).await?;
    deleting_an_environment_removes_its_unshared_upload(&fixture, &uploads).await?;
    shared_upload_survives_peer_deletion(deps, &fixture, &uploads).await?;
    deleting_the_last_environment_removes_the_upload(&fixture, &uploads).await?;
    Ok(())
}

/// The same component stored in two environments of one account shares one upload; another
/// account gets its own upload.
async fn store_deduplicated_uploads(fixture: &UploadDedup) -> anyhow::Result<StoredUploads> {
    let fresh = fixture
        .owner
        .component(&fixture.first.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let owner_objects = fixture.list(fixture.owner_namespace()).await?;
    assert_eq!(owner_objects.len(), 1);
    let reused = fixture
        .owner
        .component(&fixture.second.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let isolated = fixture
        .other
        .component(&fixture.separate.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let separate_objects = fixture.list(fixture.separate_namespace()).await?;
    assert_eq!(separate_objects.len(), 1);
    assert_eq!(fresh.wasm_hash, isolated.wasm_hash);
    assert_eq!(
        upload_response_contract(&fresh)?,
        upload_response_contract(&reused)?
    );

    fixture
        .wait_for_owner_blobs("one owner upload", |keys| keys.len() <= 1)
        .await?;
    assert_eq!(
        fixture.list(fixture.owner_namespace()).await?,
        owner_objects
    );
    Ok(StoredUploads {
        reused,
        owner_objects,
        separate_objects,
    })
}

/// Deleting the first environment collects the upload that only it references.
async fn deleting_an_environment_removes_its_unshared_upload(
    fixture: &UploadDedup,
    uploads: &StoredUploads,
) -> anyhow::Result<()> {
    let client = fixture.owner.registry_service_client().await;
    let sentinel = serde_json::from_value(json!({"componentName": "probe:collection"}))?;
    client
        .create_component(
            &fixture.first.id.0,
            &sentinel,
            EMPTY_COMPONENT_WASM.to_vec(),
            None::<Vec<u8>>,
        )
        .await?;
    let sentinel_key = fixture
        .list(fixture.owner_namespace())
        .await?
        .into_iter()
        .find(|key| !uploads.owner_objects.contains(key))
        .expect("the first environment's unshared upload exists before deletion");
    client
        .delete_environment(&fixture.first.id.0, fixture.first.revision.into())
        .await?;
    fixture
        .wait_for_owner_blobs("the collection of the unshared upload", |keys| {
            !keys.contains(&sentinel_key)
        })
        .await
}

/// The shared upload still serves the second environment after the first one is deleted, also
/// for a compilation from scratch.
async fn shared_upload_survives_peer_deletion(
    deps: &EnvBasedTestDependencies,
    fixture: &UploadDedup,
    uploads: &StoredUploads,
) -> anyhow::Result<()> {
    let reused = &uploads.reused;
    let expected = tokio::fs::read(
        deps.component_directory()
            .join("it_agent_counters_release.wasm"),
    )
    .await?;
    assert_eq!(
        grpc_registry(deps)
            .download_component(reused.id, reused.revision)
            .await?,
        expected
    );
    fixture
        .blob_storage
        .with("component_upload_deduplication", "clear_compiled_cache")
        .delete_dir(
            BlobStorageNamespace::CompilationCache,
            Path::new(&reused.wasm_hash.to_string()),
        )
        .await?;
    let agent = agent_key!("Counter", "first-start-after-peer-deletion");
    fixture.owner.start_agent(&reused.id, agent.clone()).await?;
    let result = fixture
        .owner
        .invoke_and_await_agent(reused, &agent, "increment", data_value!())
        .await?;
    assert_eq!(result.into_return_value(), Some(SchemaValue::U32(1)));
    assert_eq!(
        fixture.list(fixture.owner_namespace()).await?,
        uploads.owner_objects
    );
    Ok(())
}

/// Deleting the second environment collects the owner's last upload and leaves the other
/// account's upload alone.
async fn deleting_the_last_environment_removes_the_upload(
    fixture: &UploadDedup,
    uploads: &StoredUploads,
) -> anyhow::Result<()> {
    fixture
        .owner
        .registry_service_client()
        .await
        .delete_environment(&fixture.second.id.0, fixture.second.revision.into())
        .await?;
    fixture
        .wait_for_owner_blobs("no owner uploads", |keys| keys.is_empty())
        .await?;
    assert_eq!(
        fixture.list(fixture.separate_namespace()).await?,
        uploads.separate_objects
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

/// The provision config of the agent type `agent` in `component`.
fn provision<'a>(component: &'a ComponentDto, agent: &str) -> Option<&'a AgentTypeProvisionConfig> {
    component
        .metadata
        .agent_type_provision_configs
        .get(&AgentTypeName(agent.to_string()))
}

/// The config entries of the agent type `agent` in `component`, as paths and values.
fn config_values(component: &ComponentDto, agent: &str) -> Vec<(Vec<String>, SchemaValue)> {
    provision(component, agent)
        .map(|config| config.config.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|binding| {
            let ConfigBindingSource::Static(value) = &binding.value_source;
            (binding.path.clone(), value.value().clone())
        })
        .collect()
}

/// Asserts that the read by ID, the read by name and the environment listing all return
/// `expected`.
async fn assert_component_reads(
    client: &RegistryServiceClientLive,
    env: &Environment,
    expected: &ComponentDto,
) -> anyhow::Result<()> {
    assert_eq!(&client.get_component(&expected.id.0).await?, expected);
    assert_eq!(
        &client
            .get_environment_component(&env.id.0, &expected.component_name.0)
            .await?,
        expected
    );
    assert_eq!(
        client.list_environment_components(&env.id.0).await?.values,
        vec![expected.clone()]
    );
    Ok(())
}

/// Package metadata whose layer digest matches [`EMPTY_COMPONENT_WASM`].
fn package_metadata() -> serde_json::Value {
    json!({
        "source": "./fixture.tar",
        "packageDigest": format!("sha256:{}", "12".repeat(32)),
        "layerDigest": "sha256:24eaf3439a60c96764c4f2c92a0a81b52bd4fe5d5b91f090184a0f6486b1bf29",
    })
}

/// [`package_metadata`] with a layer digest that does not match the uploaded Wasm.
fn wrong_layer_digest_metadata() -> serde_json::Value {
    let mut metadata = package_metadata();
    metadata["layerDigest"] = json!(format!("sha256:{}", "34".repeat(32)));
    metadata
}

/// Asserts that one of the `errors` of a 400 names `component` and its digest. Several
/// component processing errors share the code, so the message tells them apart.
#[track_caller]
fn assert_layer_digest_error(errors: &[String], component: &str) {
    assert!(
        errors
            .iter()
            .any(|error| error.contains(component) && error.contains("digest")),
        "{errors:?}"
    );
}

#[test]
#[tracing::instrument]
async fn create_and_get_component(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;

    let component = test
        .user
        .component(&test.env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    assert_component_reads(&test.client, &test.env, &component).await?;

    Ok(())
}

#[test]
async fn create_rejects_a_wrong_layer_digest(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let bad = serde_json::from_value(json!({
        "componentName": "probe:bad-layer",
        "packageMetadata": wrong_layer_digest_metadata(),
    }))?;

    let result = test
        .client
        .create_component(
            &test.env.id.0,
            &bad,
            EMPTY_COMPONENT_WASM.to_vec(),
            None::<Vec<u8>>,
        )
        .await;

    assert_api_error(&result, 400, error_code::COMPONENT_PROCESSING_ERROR);
    let Err(golem_client::Error::Item(RegistryServiceCreateComponentError::Error400(body))) =
        &result
    else {
        unreachable!()
    };
    assert_layer_digest_error(&body.errors, "bad-layer");
    assert!(
        test.client
            .list_environment_components(&test.env.id.0)
            .await?
            .values
            .is_empty()
    );
    Ok(())
}

#[test]
async fn package_metadata_roundtrips(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;

    for (name, metadata) in [
        ("probe:packaged", package_metadata()),
        ("probe:local", json!(null)),
    ] {
        let mut request = json!({ "componentName": name });
        if !metadata.is_null() {
            request["packageMetadata"] = metadata.clone();
        }
        let request = serde_json::from_value(request)?;
        let created = test
            .client
            .create_component(
                &test.env.id.0,
                &request,
                EMPTY_COMPONENT_WASM.to_vec(),
                None::<Vec<u8>>,
            )
            .await?;
        assert_eq!(serde_json::to_value(&created)?["packageMetadata"], metadata);
        let fetched = test.client.get_component(&created.id.0).await?;
        assert_eq!(serde_json::to_value(&fetched)?["packageMetadata"], metadata);
    }
    Ok(())
}

#[test]
async fn update_rejects_a_wrong_layer_digest_and_a_wasm_upload_clears_metadata(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let client = &test.client;
    let request = serde_json::from_value(json!({
        "componentName": "probe:packaged",
        "packageMetadata": package_metadata(),
    }))?;
    let created = client
        .create_component(
            &test.env.id.0,
            &request,
            EMPTY_COMPONENT_WASM.to_vec(),
            None::<Vec<u8>>,
        )
        .await?;
    let fetched = client.get_component(&created.id.0).await?;

    let revision = json!({ "currentRevision": created.revision });
    let mut invalid_update = revision.clone();
    invalid_update["packageMetadata"] = wrong_layer_digest_metadata();
    let result = client
        .update_component(
            &created.id.0,
            &serde_json::from_value(invalid_update)?,
            Some(EMPTY_COMPONENT_WASM.to_vec()),
            None::<Vec<u8>>,
        )
        .await;
    assert_api_error(&result, 400, error_code::COMPONENT_PROCESSING_ERROR);
    let Err(golem_client::Error::Item(RegistryServiceUpdateComponentError::Error400(body))) =
        &result
    else {
        unreachable!()
    };
    assert_layer_digest_error(&body.errors, "packaged");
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
            Some(EMPTY_COMPONENT_WASM.to_vec()),
            None::<Vec<u8>>,
        )
        .await?;
    assert!(ordinary_upload.package_metadata.is_none());
    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_component(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let user = &test.user;

    let component = user
        .component(&test.env.id, "it_agent_update_v1_release")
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

    assert_component_reads(&test.client, &test.env, &updated_component).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_config_vars(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let user = &test.user;

    let component = user
        .component(&test.env.id, "it_agent_update_v1_release")
        .with_agent_config(
            "CounterAgent",
            vec![config_entry(&["var1"], json!("value1"))],
        )
        .store()
        .await?;

    assert_eq!(
        config_values(&component, "CounterAgent"),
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
                        config_binding(&["var1"], json!("value11")),
                        config_binding(&["var2"], json!("value2")),
                    ]),
                    ..Default::default()
                },
            )])),
            Vec::new(),
        )
        .await?;

    assert_eq!(
        config_values(&updated_component, "CounterAgent"),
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
    let test = ManualDeployEnv::new(deps).await?;
    let user = &test.user;

    let component = user
        .component(&test.env.id, "it_agent_update_v1_release")
        .with_agent_config(
            "CounterAgent",
            vec![config_entry(&["var1"], json!("value1"))],
        )
        .store()
        .await?;

    assert!(provision(&component, "CounterAgent").is_some());

    let mut other_agent = component.metadata.agent_types[0].declaration.clone();
    other_agent.type_name = AgentTypeName("OtherAgent".to_string());
    other_agent.description = "Constructs the agent OtherAgent".to_string();

    let updated_component = test
        .client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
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
                ..component_update(component.revision)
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
    assert!(provision(&updated_component, "OtherAgent").is_some());
    assert!(provision(&updated_component, "CounterAgent").is_none());

    Ok(())
}

#[test]
#[tracing::instrument]
async fn component_update_rejects_new_agent_type_without_initial_permissions(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;

    let component = test
        .user
        .component(&test.env.id, "it_agent_update_v1_release")
        .store()
        .await?;

    let mut new_agent = component.metadata.agent_types[0].declaration.clone();
    new_agent.type_name = AgentTypeName("OtherAgent".to_string());
    new_agent.description = "Constructs the agent OtherAgent".to_string();

    let result = test
        .client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                agent_types: Some(vec![
                    component.metadata.agent_types[0].declaration.clone(),
                    new_agent,
                ]),
                agent_type_provision_config_updates: Some(BTreeMap::from([(
                    AgentTypeName("OtherAgent".to_string()),
                    AgentTypeProvisionConfigUpdate::default(),
                )])),
                ..component_update(component.revision)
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
    assert_eq!(
        error.code,
        error_code::NEW_AGENT_TYPE_MISSING_INITIAL_PERMISSIONS
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn component_update_preserves_existing_provision_config_when_omitted(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;

    let component = test
        .user
        .component(&test.env.id, "it_agent_update_v1_release")
        .with_agent_config(
            "CounterAgent",
            vec![config_entry(&["var1"], json!("value1"))],
        )
        .store()
        .await?;

    let updated_component = test
        .client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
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
                ..component_update(component.revision)
            },
            None::<File>,
            None::<File>,
        )
        .await?;

    assert_eq!(
        config_values(&updated_component, "CounterAgent"),
        vec![(
            vec!["var1".to_string()],
            SchemaValue::String("value1".to_string())
        )]
    );
    assert_eq!(
        provision(&updated_component, "CounterAgent")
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
    let test = ManualDeployEnv::new(deps).await?;

    let component = test
        .user
        .component(&test.env.id, "it_agent_update_v1_release")
        .store()
        .await?;
    let result = test
        .client
        .update_component(
            &component.id.0,
            &component_update(component.revision.next()?),
            None::<File>,
            None::<File>,
        )
        .await;

    assert_api_error(&result, 409, error_code::CONCURRENT_UPDATE);

    Ok(())
}

/// A component stored in an environment with the compatibility check set to
/// `compatibility_check`, and the result of an update that only asks to allow an incompatible
/// config.
struct ResetOverride {
    component: ComponentDto,
    result: Result<ComponentDto, golem_client::Error<RegistryServiceUpdateComponentError>>,
}

async fn update_with_reset_override(
    deps: &EnvBasedTestDependencies,
    compatibility_check: bool,
) -> anyhow::Result<ResetOverride> {
    let mut test = ManualDeployEnv::new(deps).await?;
    test.set_compatibility_check(compatibility_check).await?;

    let component = test
        .user
        .component(&test.env.id, "it_agent_update_v1_release")
        .store()
        .await?;

    let result = test
        .client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                allow_incompatible_config: true,
                ..component_update(component.revision)
            },
            None::<File>,
            None::<File>,
        )
        .await;
    Ok(ResetOverride { component, result })
}

#[test]
#[tracing::instrument]
async fn component_update_rejects_reset_override_when_compatibility_check_enabled(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ResetOverride { result, .. } = update_with_reset_override(deps, true).await?;

    assert_api_error(
        &result,
        409,
        error_code::RESET_OVERRIDE_REQUIRES_COMPATIBILITY_CHECK_DISABLED,
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn component_update_allows_reset_override_when_compatibility_check_disabled(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ResetOverride { component, result } = update_with_reset_override(deps, false).await?;
    let updated = result?;

    assert_eq!(updated.id, component.id);
    assert_ne!(updated.revision, component.revision);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn delete_component(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let client = &test.client;

    let component = test
        .user
        .component(&test.env.id, "it_agent_update_v1_release")
        .store()
        .await?;
    client
        .delete_component(&component.id.0, component.revision.into())
        .await?;

    {
        let result = client.get_component(&component.id.0).await;
        assert_api_error(&result, 404, error_code::COMPONENT_NOT_FOUND);
    }

    {
        let result = client
            .get_environment_component(&test.env.id.0, &component.component_name.0)
            .await;
        assert_api_error(&result, 404, error_code::COMPONENT_NOT_FOUND);
    }

    {
        let fetched_components = client.list_environment_components(&test.env.id.0).await?;
        assert_eq!(fetched_components.values, vec![]);
    }
    Ok(())
}

#[test]
#[tracing::instrument]
async fn create_component_with_plugins_and_update_installations(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let user = &test.user;
    let client = &test.client;
    let env = &test.env;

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

    let plugin_parameters = BTreeMap::from([(
        "settings".to_string(),
        json!({"batchLimit": 19, "labels": ["api", "test"]}).to_string(),
    )]);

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

    let all_plugins = provision(&component, "Repository")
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
                ..component_update(component.revision)
            },
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await?;

    let all_plugins_v2 = provision(&component_v2, "Repository")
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
                ..component_update(component_v2.revision)
            },
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await?;

    let all_plugins_v3 = provision(&component_v3, "Repository")
        .map(|config| config.plugins.as_slice())
        .unwrap_or_default();
    assert_eq!(all_plugins_v3.len(), 0);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_component_with_plugin(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let user = &test.user;
    let client = &test.client;
    let env = &test.env;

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

    let plugin_parameters = BTreeMap::from([(
        "settings".to_string(),
        json!({"batchLimit": 23, "labels": ["agent", "test"]}).to_string(),
    )]);

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .store()
        .await?;

    let updated_component = client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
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
                ..component_update(component.revision)
            },
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await?;

    let all_updated_plugins = provision(&updated_component, "Repository")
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
    let test = ManualDeployEnv::new(deps).await?;

    let component = test
        .user
        .component(&test.env.id, "it_initial_file_system_release")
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

    let all_files = provision(&component, "FileReadWrite")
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
    let test = ManualDeployEnv::new(deps).await?;
    let client = &test.client;

    let component = test
        .user
        .component(&test.env.id, "it_agent_update_v1_release")
        .store()
        .await?;
    client
        .delete_component(&component.id.0, component.revision.into())
        .await?;

    let recreated_component = test
        .user
        .component(&test.env.id, "it_agent_update_v1_release")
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

/// The declaration of the `CounterAgent` of the `it_agent_counters_release` test component.
fn counter_agent_type_schema() -> AgentTypeSchema {
    AgentTypeSchema {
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
    }
}

#[test]
#[tracing::instrument]
async fn list_agent_types(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let user = &test.user;
    let client = &test.client;
    let env = &test.env;

    let agent_type_schema = counter_agent_type_schema();

    let component = client
        .create_component(
            &env.id.0,
            &ComponentCreation {
                package_metadata: None,
                component_name: ComponentName("it:agent-counters".to_string()),
                component_provision_config: Default::default(),
                agent_types: vec![agent_type_schema.clone()],
                oplog_processor_config: None,
                agent_type_provision_configs: BTreeMap::from([(
                    agent_type_schema.type_name.clone(),
                    default_agent_type_provision_config_creation(user.account_email.clone()),
                )]),
                tools: Vec::new(),
                tool_middlewares: Vec::new(),
                tool_middleware_provision_configs: BTreeMap::new(),
                tool_deployment_configs: BTreeMap::new(),
            },
            File::open(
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

/// A component creation named `name` that declares no agent types and provisions the agent
/// type `Repository` with `plugin_installations`.
fn duplicate_plugin_creation(
    name: &str,
    plugin_installations: Vec<PluginInstallation>,
) -> ComponentCreation {
    ComponentCreation {
        package_metadata: None,
        component_name: ComponentName(name.to_string()),
        component_provision_config: Default::default(),
        agent_types: Vec::new(),
        oplog_processor_config: None,
        agent_type_provision_configs: BTreeMap::from([(
            AgentTypeName("Repository".to_string()),
            AgentTypeProvisionConfigCreation {
                initial_permissions: AgentTypeInitialPermissions::default_for_recipient(
                    RecipientPattern::Any,
                ),
                plugin_installations,
                env: BTreeMap::new(),
                config: Vec::new(),
                files: BTreeMap::new(),
            },
        )]),
        tools: Vec::new(),
        tool_middlewares: Vec::new(),
        tool_middleware_provision_configs: BTreeMap::new(),
        tool_deployment_configs: BTreeMap::new(),
    }
}

#[test]
async fn processor_declaration_is_required_and_validated_on_upload(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let path = deps
        .component_directory()
        .join("oplog_processor_release.wasm");
    let declaration = extract_component_metadata(&path, true, true)
        .await?
        .oplog_processor_config
        .expect("fixture declares processor config");
    let wasm = tokio::fs::read(path).await?;
    let mut creation = ComponentCreation {
        component_name: ComponentName("processor-validation".into()),
        package_metadata: None,
        component_provision_config: Default::default(),
        agent_types: Vec::new(),
        oplog_processor_config: None,
        agent_type_provision_configs: BTreeMap::new(),
        tools: Vec::new(),
        tool_deployment_configs: BTreeMap::new(),
        tool_middlewares: Vec::new(),
        tool_middleware_provision_configs: BTreeMap::new(),
    };

    let invalid = |value_type| {
        let mut invalid = declaration.clone();
        invalid.fields[0].value_type = value_type;
        invalid.fields[0].default_value = None;
        invalid
    };
    let too_deep = (0..32).fold(SchemaType::string(), |ty, _| SchemaType::list(ty));
    let mut oversized = declaration.clone();
    oversized.fields[0].path = vec!["a".repeat(256 * 1024)];

    for (case, input) in [
        ("missing declaration", None),
        (
            "nested Secret type",
            Some(invalid(SchemaType::list(SchemaType::secret(
                SecretSpec::default(),
            )))),
        ),
        ("excessive nesting", Some(invalid(too_deep))),
        (
            "excessive type count",
            Some(invalid(SchemaType::tuple(vec![SchemaType::u32(); 4096]))),
        ),
        ("excessive declaration bytes", Some(oversized)),
    ] {
        creation.oplog_processor_config = input;
        let result = test
            .client
            .create_component(&test.env.id.0, &creation, wasm.clone(), None::<Vec<u8>>)
            .await;
        assert!(result.is_err(), "registry accepted {case}");
        assert_api_error(&result, 400, error_code::COMPONENT_PROCESSING_ERROR);
    }

    creation.oplog_processor_config = Some(declaration.clone());
    let result = test
        .client
        .create_component(
            &test.env.id.0,
            &creation,
            EMPTY_COMPONENT_WASM.to_vec(),
            None::<Vec<u8>>,
        )
        .await;
    assert_api_error(&result, 400, error_code::COMPONENT_PROCESSING_ERROR);

    let processor = test
        .client
        .create_component(&test.env.id.0, &creation, wasm.clone(), None::<Vec<u8>>)
        .await?;
    let result = test
        .client
        .update_component(
            &processor.id.0,
            &component_update(processor.revision),
            Some(wasm.clone()),
            None::<Vec<u8>>,
        )
        .await;
    assert_api_error(&result, 400, error_code::COMPONENT_PROCESSING_ERROR);

    let result = test
        .client
        .update_component(
            &processor.id.0,
            &ComponentUpdate {
                oplog_processor_config: Some(invalid(SchemaType::secret(SecretSpec::default()))),
                ..component_update(processor.revision)
            },
            Some(wasm.clone()),
            None::<Vec<u8>>,
        )
        .await;
    assert_api_error(&result, 400, error_code::COMPONENT_PROCESSING_ERROR);

    let result = test
        .client
        .update_component(
            &processor.id.0,
            &ComponentUpdate {
                oplog_processor_config: Some(declaration.clone()),
                ..component_update(processor.revision)
            },
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await;
    assert_api_error(&result, 400, error_code::COMPONENT_PROCESSING_ERROR);

    let first_deployment = test.user.deploy_environment(test.env.id).await?;
    let mut changed = declaration;
    let callback = changed
        .fields
        .iter_mut()
        .find(|field| field.path == ["callback-url"])
        .expect("fixture declares callback-url");
    callback.default_value = Some(SchemaValue::Option {
        inner: Some(Box::new(SchemaValue::String(
            "https://callback.example.invalid/".into(),
        ))),
    });
    let updated = test
        .client
        .update_component(
            &processor.id.0,
            &ComponentUpdate {
                oplog_processor_config: Some(changed),
                ..component_update(processor.revision)
            },
            Some(wasm),
            None::<Vec<u8>>,
        )
        .await?;
    assert_eq!(processor.wasm_hash, updated.wasm_hash);
    assert_ne!(processor.hash, updated.hash);
    assert_eq!(processor.to_diffable()?.hash()?, processor.hash);
    assert_eq!(updated.to_diffable()?.hash()?, updated.hash);
    let second_deployment = test.user.deploy_environment(test.env.id).await?;
    assert_ne!(
        first_deployment.deployment_hash,
        second_deployment.deployment_hash
    );
    Ok(())
}

#[test]
async fn component_installation_update_rejects_invalid_processor_parameters(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let processor = test
        .user
        .component(&test.env.id, "oplog_processor_release")
        .store()
        .await?;
    let component = test
        .user
        .component(&test.env.id, "it_agent_counters_release")
        .store()
        .await?;

    let update = |settings: serde_json::Value| ComponentUpdate {
        component_provision_config: Some(ComponentProvisionConfigCreation {
            plugin_installations: vec![PluginInstallation {
                installation_name: "audit".into(),
                source: PluginInstallationSource::Component(PluginComponentSource {
                    component_name: processor.component_name.clone(),
                }),
                priority: PluginPriority(0),
                parameters: BTreeMap::from([("settings".into(), settings.to_string())]),
            }],
            ..Default::default()
        }),
        ..component_update(component.revision)
    };
    let result = test
        .client
        .update_component(
            &component.id.0,
            &update(json!({"batchLimit": "7", "labels": ["audit"]})),
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await;
    assert_api_error(&result, 400, error_code::COMPONENT_PROCESSING_ERROR);

    test.client
        .update_component(
            &component.id.0,
            &update(json!({"batchLimit": 7, "labels": ["audit"]})),
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await?;
    Ok(())
}

/// An update that installs an oplog processor by its component name reads the processor with
/// today's view check. That read is part of the update, so the update writes its own audit record
/// and no record of the processor's view.
#[test]
async fn installing_a_processor_by_name_writes_only_the_update_record(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let processor = test
        .user
        .component(&test.env.id, "oplog_processor_release")
        .store()
        .await?;
    let component = test
        .user
        .component(&test.env.id, "it_agent_counters_release")
        .store()
        .await?;
    let staging = AuditStaging::connect(deps).await?;
    let environment_id = test.env.id;
    let count =
        async |operation| anyhow::Ok(staging.rows_of(environment_id, operation).await?.len());
    let views_before = count(CatalogOperation::ViewComponent).await?;
    let updates_before = count(CatalogOperation::UpdateComponent).await?;

    test.client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                component_provision_config: Some(ComponentProvisionConfigCreation {
                    plugin_installations: vec![PluginInstallation {
                        installation_name: "audit".into(),
                        source: PluginInstallationSource::Component(PluginComponentSource {
                            component_name: processor.component_name.clone(),
                        }),
                        priority: PluginPriority(0),
                        parameters: BTreeMap::from([(
                            "settings".into(),
                            json!({"batchLimit": 7, "labels": ["audit"]}).to_string(),
                        )]),
                    }],
                    ..Default::default()
                }),
                ..component_update(component.revision)
            },
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await?;

    assert_eq!(
        count(CatalogOperation::ViewComponent).await?,
        views_before,
        "the read of the processor writes no record"
    );
    assert_eq!(
        count(CatalogOperation::UpdateComponent).await?,
        updates_before + 1
    );
    Ok(())
}

#[test]
#[tracing::instrument]
async fn create_component_with_duplicate_plugin_priorities_fails(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let user = &test.user;
    let client = &test.client;
    let env = &test.env;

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
            &duplicate_plugin_creation(
                "duplicate-priority",
                vec![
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
            ),
            File::open(
                deps.component_directory()
                    .join("it_agent_counters_release.wasm"),
            )
            .await?,
            None::<Vec<u8>>,
        )
        .await;

    // The creation has no provision config for the agent types of the component, so the
    // registry rejects it with AGENT_TYPE_NOT_DECLARED and not with a plugin conflict. The check
    // thus covers only the status.
    assert_api_status(&result, 400);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn create_component_with_duplicate_plugin_installation_names_fails(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let user = &test.user;
    let client = &test.client;
    let env = &test.env;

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
            &duplicate_plugin_creation(
                "duplicate-grant",
                vec![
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
            ),
            File::open(
                deps.component_directory()
                    .join("it_agent_counters_release.wasm"),
            )
            .await?,
            None::<Vec<u8>>,
        )
        .await;

    // The creation has no provision config for the agent types of the component, so the
    // registry rejects it with AGENT_TYPE_NOT_DECLARED and not with a plugin conflict. The check
    // thus covers only the status.
    assert_api_status(&result, 400);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_component_with_duplicate_plugin_priorities_fails(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let user = &test.user;
    let client = &test.client;
    let env = &test.env;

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
                ..component_update(component.revision)
            },
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await;

    assert_api_error(&result, 409, error_code::PLUGIN_PRIORITY_CONFLICT);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_component_with_duplicate_plugin_installation_names_fails(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let user = &test.user;
    let client = &test.client;
    let env = &test.env;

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
                ..component_update(component.revision)
            },
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await;

    assert_api_error(&result, 409, error_code::PLUGIN_INSTALLATION_NAME_CONFLICT);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn create_with_agent_config(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;

    test.user
        .component(&test.env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .with_agent_config(
            "ConfigAgent",
            vec![
                config_entry(&["foo"], json!(1)),
                config_entry(&["nested", "a"], json!(true)),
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
    let test = ManualDeployEnv::new(deps).await?;

    let result = test
        .user
        .component(&test.env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .with_agent_config("ConfigAgent", vec![config_entry(&["foo"], json!(true))])
        .store()
        .await
        .map_err(|error| {
            error
                .downcast::<golem_client::Error<RegistryServiceCreateComponentError>>()
                .unwrap()
        });

    assert_api_error(&result, 400, error_code::AGENT_CONFIG_TYPE_MISMATCH);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn agent_config_with_undeclared_path_fails_with_409(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;

    let result = test
        .user
        .component(&test.env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .with_agent_config(
            "ConfigAgent",
            vec![config_entry(&["undeclared"], json!(true))],
        )
        .store()
        .await
        .map_err(|error| {
            error
                .downcast::<golem_client::Error<RegistryServiceCreateComponentError>>()
                .unwrap()
        });

    assert_api_error(&result, 409, error_code::AGENT_CONFIG_NOT_DECLARED);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn add_new_agent_config_entry_during_update(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let user = &test.user;

    let component = user
        .component(&test.env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .with_agent_config("ConfigAgent", vec![config_entry(&["foo"], json!(1))])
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
                    config_binding(&["foo"], json!(2)),
                    config_binding(&["bar"], json!("value")),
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
    let test = ManualDeployEnv::new(deps).await?;
    let user = &test.user;

    let component = user
        .component(&test.env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .with_agent_config("ConfigAgent", vec![config_entry(&["foo"], json!(1))])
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
                        config_binding(&["foo"], json!(2)),
                        config_binding(&["bar"], json!(1)),
                    ]),
                    ..Default::default()
                },
            )])),
            Vec::new(),
        )
        .await
        .map_err(|error| {
            error
                .downcast::<golem_client::Error<RegistryServiceUpdateComponentError>>()
                .unwrap()
        });

    assert_api_error(&result, 400, error_code::AGENT_CONFIG_TYPE_MISMATCH);

    Ok(())
}
