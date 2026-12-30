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

use crate::repo::{Deps, TestDb, test_environment_default_card_record};
use anyhow::Error;
use assert2::{assert, check, let_assert};
use async_trait::async_trait;
use futures::FutureExt;
use futures::future::join_all;
use golem_common::base_model::account_path::AccountPath;
use golem_common::base_model::agent::{
    AgentIdBinding, AgentIdBindingDetails, AgentMode, AgentTypeName, CorsOptions,
    HttpEndpointDetails, HttpMethod, HttpMountDetails, PathSegment, Snapshotting,
};
use golem_common::base_model::authority::{
    AccountTarget, AgentTarget, AgentTypeTarget, AuthorizationRequest, CardTokenId,
    CatalogOperation, Class, Decision, Denial, EntityIdText, Grantors, Operation, PresentedToken,
    Resource, Scope, SessionRef, Target, ToolTarget,
};
use golem_common::base_model::caller::{
    AccountAuthentication, AccountPrincipal, AgentPrincipal, Caller, Principal, ToolPrincipal,
};
use golem_common::base_model::caller::{GolemSubject, Pair};
use golem_common::base_model::card::v2;
use golem_common::base_model::card::v2::{AgentPlace, Directory, EntityOwner, EnvironmentPlace};
use golem_common::base_model::component_metadata::KnownExports;
use golem_common::base_model::entity::{AgentEntity, EntityInvocationRef};
use golem_common::base_model::volume::{VolumeAuthPath, VolumeConfig, VolumeKind, VolumeRevision};
use golem_common::model::Timestamp as GolemTimestamp;
use golem_common::model::account::{AccountEmail, AccountId, AccountRevision, AccountSetPlan};
use golem_common::model::account_usage::{
    AccountUsagePeriod, AdminResourceGrantChangeValue, AdminResourceGrantDimension,
    AdminResourceGrantEventType, AdminResourceGrantReason, BYTE_NANOSECONDS_PER_GB_SECOND,
    DisabledResourceLimit, FUEL_PER_GCU, FiniteResourceLimit, MonthlyUsageMode,
    MonthlyUsageModeTransitionSource, ResourceLimitValue, StorageLimitDisabledReason,
    StorageResourceLimitValue,
};
use golem_common::model::agent_config::CanonicalAgentConfigPath;
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretPath, AgentSecretReadMode, AgentSecretRevision,
    AgentSecretRevisionSelector, CanonicalAgentSecretPath,
};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::card::owner::{ComponentOwnerPattern, EnvironmentOwnerPattern};
use golem_common::model::card::{
    Card, CardId, CardManagedBy, CardManagedByAccountRoot, CardManagedByAgentInitial,
    CardManagedByRuntimeDerived, PermissionPattern, PolymorphicCard, StoredCard,
};
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::component_metadata::{AgentTypeProvisionConfig, ComponentMetadata};
use golem_common::model::deployment::{DeploymentRevision, DeploymentSummary};
use golem_common::model::diff::{self, Hashable};
use golem_common::model::environment::{
    EnvironmentCreation, EnvironmentId, EnvironmentName, EnvironmentUpdate,
};
use golem_common::model::golem_issuer::GolemIssuer;
use golem_common::model::http_api_deployment::HttpApiDeploymentAgentOptions;
use golem_common::model::json::NormalizedJsonValue;
use golem_common::model::plan::PlanId;
use golem_common::model::tool::{
    CompiledToolBinding, ConfigKeyScope, HostToolId, RegisteredTool, SecretKeyScope,
    TOOL_METADATA_WIT_VERSION, ToolBindingInput, ToolBindingOwner, ToolDeclarationConfig,
    ToolDeploymentMetadata, ToolFilesystemAccess, ToolName, ToolProvisionConfig, ToolRegistration,
    ToolSource,
};
use golem_common::model::tool_middleware::compile::compile_tool_middleware_chains;
use golem_common::model::tool_middleware::{
    CompiledToolMiddlewareOccurrence, RegisteredToolMiddleware, ToolMiddlewareInstallation,
    ToolMiddlewareMergeMode, ToolMiddlewareName, ToolMiddlewareSource,
};
use golem_common::model::tool_middleware_release::{
    ToolMiddlewareReleaseId, tool_middleware_metadata_digest,
};
use golem_common::model::tool_release::{
    SystemToolAvailability, SystemToolReleaseProvision, ToolPublication, ToolPublicationPlanAction,
    ToolReleaseId,
};
use golem_common::model::{AgentFingerprint, AgentId, InvocationId, OplogIndex};
use golem_common::schema::tool::compatibility::ToolCompatibilityMode;
use golem_common::schema::tool::{
    CommandNode, CommandTree, Doc, Globals, Tool, ToolMiddleware, ToolMiddlewareScope,
};
use golem_common::schema::{
    AgentConstructorSchema, AgentMethodSchema, AgentTypeKind, AgentTypeSchema, InputSchema,
    NamedField, OutputSchema, SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue,
};
use golem_registry_service::config::RegistryServiceConfig;
use golem_registry_service::repo::account::DbAccountRepo;
use golem_registry_service::repo::account_resource_override::{
    AdminResourceGrantRepoError, OverridePolicyViolation, SetAccountResourceOverrideError,
};
use golem_registry_service::repo::account_usage::{DbAccountUsageRepo, SetMonthlyUsageModeError};
use golem_registry_service::repo::application::DbApplicationRepo;
use golem_registry_service::repo::card::{CardRepo, DbCardRepo};
use golem_registry_service::repo::card_store::{
    CardStoreRepo, CardStoreRepoError, DbCardStoreRepo,
};
use golem_registry_service::repo::card_token::{
    CardTokenMetadata, CardTokenRecord, CardTokenRepo, CardTokenRepoError, DbCardTokenRepo,
};
use golem_registry_service::repo::component::{ComponentRepo, DbComponentRepo};
use golem_registry_service::repo::deployment::{DbDeploymentRepo, DeploymentRepo};
use golem_registry_service::repo::environment::{
    DbEnvironmentRepo, EnvironmentExtRevisionRecord, EnvironmentRevisionRecord,
    EnvironmentVisibilityFilter, EnvironmentVisibilityScope,
};
use golem_registry_service::repo::environment_tool_grant::EnvironmentToolGrantRepoError;
use golem_registry_service::repo::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrantRepoError;
use golem_registry_service::repo::installation::InstallationRepo;
use golem_registry_service::repo::limit::{DbLimitRepo, LimitRepo, LimitRepoError};
use golem_registry_service::repo::model::account::{
    AccountDeletionHoldRecord, AccountExtRevisionRecord, AccountRepoError, AccountRevisionRecord,
};
use golem_registry_service::repo::model::account_resource_override::{
    AccountResourceOverrideDimension, AccountResourceOverrideReason, AccountResourceOverrideRecord,
    AccountResourceOverrideSource,
};
use golem_registry_service::repo::model::account_usage::{
    MonthlyUsageAttribution, UsageTracking, UsageType,
};
use golem_registry_service::repo::model::agent_secrets::{
    AgentSecretCreationRecord, AgentSecretRevisionRecord,
};
use golem_registry_service::repo::model::application::{
    ApplicationExtRevisionRecord, ApplicationRepoError, ApplicationRevisionRecord,
};
use golem_registry_service::repo::model::audit::{
    DeletableRevisionAuditFields, ImmutableAuditFields,
};
use golem_registry_service::repo::model::card::CardRecord;
use golem_registry_service::repo::model::component::{ComponentRepoError, ComponentRevisionRecord};
use golem_registry_service::repo::model::deployment::{
    CurrentDeploymentExtRevisionRecord, CurrentDeploymentRevisionRecord, DeployRepoError,
    DeploymentAgentToolBindingRecord, DeploymentComponentRevisionRecord,
    DeploymentRegisteredAgentTypeRecord, DeploymentRegisteredToolRecord,
    DeploymentRevisionCreationRecord, PreparedAgentType,
};
use golem_registry_service::repo::model::environment::EnvironmentRepoError;
use golem_registry_service::repo::model::environment_tool_grant::EnvironmentToolGrantRecord;
use golem_registry_service::repo::model::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrantRecord;
use golem_registry_service::repo::model::hash::SqlBlake3Hash;
use golem_registry_service::repo::model::http_api_deployment::{
    HttpApiDeploymentData, HttpApiDeploymentRepoError, HttpApiDeploymentRevisionRecord,
};
use golem_registry_service::repo::model::mcp_deployment::{
    McpDeploymentData, McpDeploymentRepoError, McpDeploymentRevisionRecord,
};
use golem_registry_service::repo::model::new_repo_uuid;
use golem_registry_service::repo::model::plan::PlanRecord;
use golem_registry_service::repo::model::plugin::PluginRecord;
use golem_registry_service::repo::model::tool_middleware_release::{
    TOOL_RELEASE_LIFECYCLE_DE_PUBLISHED as MIDDLEWARE_RELEASE_LIFECYCLE_DE_PUBLISHED,
    TOOL_RELEASE_LIFECYCLE_PUBLISHED as MIDDLEWARE_RELEASE_LIFECYCLE_PUBLISHED,
    TOOL_RELEASE_LIFECYCLE_SUPERSEDED as MIDDLEWARE_RELEASE_LIFECYCLE_SUPERSEDED,
    ToolMiddlewareReleaseRecord,
};
use golem_registry_service::repo::model::tool_release::{
    SYSTEM_TOOL_AVAILABILITY_GRANTABLE, TOOL_RELEASE_LIFECYCLE_DE_PUBLISHED,
    TOOL_RELEASE_LIFECYCLE_PUBLISHED, TOOL_RELEASE_LIFECYCLE_SUPERSEDED,
    TOOL_RELEASE_ORIGIN_PROTECTED_SYSTEM, TOOL_RELEASE_SOURCE_COMPONENT, ToolReleaseRecord,
};
use golem_registry_service::repo::permission_share::DbPermissionShareRepo;
use golem_registry_service::repo::plan::{DbPlanRepo, PlanRepo};
use golem_registry_service::repo::plugin::DbPluginRepo;
use golem_registry_service::repo::registry_change::{
    ChangeEventId, DbRegistryChangeRepo, NewRegistryChangeEvent, RegistryChangeEvent,
    RequiresNotificationSignal,
};
use golem_registry_service::repo::tool_middleware_release::{
    DbToolMiddlewareReleaseRepo, ToolMiddlewareReleaseRepoError,
};
use golem_registry_service::repo::tool_release::{DbToolReleaseRepo, ToolReleaseRepoError};
use golem_registry_service::repo::volume::{DbVolumeRepo, VolumeRepo, VolumeRepoError};
use golem_registry_service::services::card_store::{CardStoreError, CardStoreService};
use golem_registry_service::services::card_token::{
    CardTokenError, CardTokenOptions, CardTokenRecoveryLog, CardTokenService,
    NoopCardTokenRecoveryLog,
};
use golem_registry_service::services::component_object_store::ComponentObjectStore;
use golem_registry_service::services::limit::{LimitService, LimitServiceError};
use golem_registry_service::services::registry_change_notifier::RequiresNotificationSignalExt;
use golem_registry_service::services::registry_change_notifier::{
    RegistryChangeFence, RegistryChangeNotifier, SqliteRegistryChangeNotifier,
};
use golem_registry_service::services::{
    account::AccountService,
    account_usage::{AccountUsageService, ResourceUsageUpdate},
    application::ApplicationService,
    card::{AccountCardFilter, CardError, CardService},
    component::ComponentService,
    deployment::DeploymentService,
    environment::{EnvironmentError, EnvironmentService},
    permission_share::PermissionShareService,
    plan::PlanService,
    tool_release::{ToolReleaseError, ToolReleaseService},
};
use golem_schema::Empty;
use golem_schema::http::{CustomHttpMethod, FileMapping, LiteralSegment};
use golem_service_base::clients::registry::ResourceUsageMetering;
use golem_service_base::db::{LabelledPoolApi, LabelledPoolTransaction, Pool, PoolApi};
use golem_service_base::db::{postgres::PostgresPool, sqlite::SqlitePool};
use golem_service_base::model::auth::Authorizer;
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use golem_service_base::repo::Blob;
use golem_service_base::repo::{NumericU64, RepoResult, SqlDateTime};
use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
use golem_service_base::storage::blob::{
    BlobMetadata, BlobMissingError, BlobRangeStream, BlobStorage, BlobStorageBackend,
    BlobStorageNamespace, ExistsResult, ListedBlob, NormalizedBlobPath, PutIfAbsent,
};
use heck::ToKebabCase;
use jiff::Timestamp;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::default::Default;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use strum::IntoEnumIterator;
use uuid::Uuid;

fn finite_limit(value: u64) -> ResourceLimitValue {
    ResourceLimitValue::from_memory_value(value)
}

fn finite_storage_limit(value: u64) -> StorageResourceLimitValue {
    StorageResourceLimitValue::from_storage_value(value)
}

fn finite_change_value(value: u64) -> AdminResourceGrantChangeValue {
    AdminResourceGrantChangeValue::Finite(FiniteResourceLimit { value })
}

#[derive(Debug)]
struct FailOnceListBlobStorage {
    inner: Arc<dyn BlobStorage>,
    fail_next_list: AtomicBool,
    list_attempts: AtomicUsize,
}

impl FailOnceListBlobStorage {
    fn new(inner: Arc<dyn BlobStorage>) -> Self {
        Self {
            inner,
            fail_next_list: AtomicBool::new(true),
            list_attempts: AtomicUsize::new(0),
        }
    }
}

/// Delegates each operation to the blob storage it holds, and fails the first listing of the
/// blobs below a path, which is the call of the blob storage sweep of the account usage.
#[async_trait]
impl BlobStorageBackend for FailOnceListBlobStorage {
    async fn get_raw_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<Vec<u8>>, Error> {
        self.inner
            .get_raw(target_label, op_label, namespace, path)
            .await
    }

    async fn get_range_stream_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        offset: u64,
        length: u64,
    ) -> Result<Option<BlobRangeStream>, Error> {
        self.inner
            .get_range_stream(target_label, op_label, namespace, path, offset, length)
            .await
    }

    async fn get_metadata_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<BlobMetadata>, Error> {
        self.inner
            .get_metadata(target_label, op_label, namespace, path)
            .await
    }

    async fn put_raw_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> Result<(), Error> {
        self.inner
            .put_raw(target_label, op_label, namespace, path, data)
            .await
    }

    async fn put_raw_if_absent_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> Result<PutIfAbsent, Error> {
        self.inner
            .put_raw_if_absent(target_label, op_label, namespace, path, data)
            .await
    }

    async fn delete_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<(), Error> {
        self.inner
            .delete(target_label, op_label, namespace, path)
            .await
    }

    async fn create_dir_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<(), Error> {
        self.inner
            .create_dir(target_label, op_label, namespace, path)
            .await
    }

    async fn list_dir_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Vec<PathBuf>, Error> {
        self.inner
            .list_dir(target_label, op_label, namespace, path)
            .await
    }

    async fn list_blobs_below_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Box<[ListedBlob]>, Error> {
        self.list_attempts.fetch_add(1, Ordering::AcqRel);
        if self.fail_next_list.swap(false, Ordering::AcqRel) {
            return Err(anyhow::anyhow!("injected reconciliation list failure"));
        }
        self.inner
            .list_blobs_below(target_label, op_label, namespace, path)
            .await
    }

    async fn delete_dir_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<u64>, Error> {
        self.inner
            .delete_dir(target_label, op_label, namespace, path)
            .await
    }

    async fn exists_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<ExistsResult, Error> {
        self.inner
            .exists(target_label, op_label, namespace, path)
            .await
    }

    async fn copy_between_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        from_namespace: BlobStorageNamespace,
        from: &NormalizedBlobPath<'_>,
        to_namespace: BlobStorageNamespace,
        to: &NormalizedBlobPath<'_>,
    ) -> Result<bool, Error> {
        match self
            .inner
            .copy_between(
                target_label,
                op_label,
                from_namespace,
                from,
                to_namespace,
                to,
            )
            .await
        {
            Ok(()) => Ok(true),
            Err(error) if error.downcast_ref::<BlobMissingError>().is_some() => Ok(false),
            Err(error) => Err(error),
        }
    }
}
// Common test cases -------------------------------------------------------------------------------

trait DeploymentRepoTestExt {
    async fn deploy_current(
        &self,
        deployment_creation: DeploymentRevisionCreationRecord,
        version_check: bool,
    ) -> Result<RequiresNotificationSignal<CurrentDeploymentExtRevisionRecord>, DeployRepoError>;

    async fn set_current_deployment_current(
        &self,
        user_account_id: Uuid,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> Result<RequiresNotificationSignal<CurrentDeploymentRevisionRecord>, DeployRepoError>;
}

impl<T: DeploymentRepo + ?Sized> DeploymentRepoTestExt for T {
    async fn deploy_current(
        &self,
        deployment_creation: DeploymentRevisionCreationRecord,
        version_check: bool,
    ) -> Result<RequiresNotificationSignal<CurrentDeploymentExtRevisionRecord>, DeployRepoError>
    {
        let epoch = self
            .get_http_routing_epoch(deployment_creation.environment_id)
            .await?;
        self.deploy(deployment_creation, version_check, epoch).await
    }

    async fn set_current_deployment_current(
        &self,
        user_account_id: Uuid,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> Result<RequiresNotificationSignal<CurrentDeploymentRevisionRecord>, DeployRepoError> {
        let epoch = self.get_http_routing_epoch(environment_id).await?;
        self.set_current_deployment(
            user_account_id,
            environment_id,
            deployment_revision_id,
            epoch,
        )
        .await
    }
}

fn empty_deployment_creation(
    environment_id: Uuid,
    deployment_revision_id: i64,
    version: &str,
    user_account_id: Uuid,
) -> DeploymentRevisionCreationRecord {
    DeploymentRevisionCreationRecord {
        environment_id,
        deployment_revision_id,
        version: version.into(),
        hash: SqlBlake3Hash::empty(),
        components: vec![],
        http_api_deployments: vec![],
        mcp_deployments: vec![],
        compiled_routes: vec![],
        compiled_mcp: vec![],
        registered_agent_types: vec![],
        registered_tools: vec![],
        agent_tool_bindings: vec![],
        mcp_imports: vec![],
        tool_releases: vec![],
        registered_tool_middlewares: vec![],
        tool_declaration_middleware_chains: BTreeMap::new(),
        tool_middleware_releases: vec![],
        universal_tool_middlewares: vec![],
        tool_compatibility_mode: Default::default(),
        published_tool_middlewares: vec![],
        remote_tool_middlewares: vec![],
        environment_tool_middleware_bindings: BTreeMap::new(),
        agent_tool_middleware_bindings: BTreeMap::new(),
        created_agent_secrets: vec![],
        updated_agent_secrets: vec![],
        replaced_agent_secrets: vec![],
        created_resource_definitions: vec![],
        created_retry_policies: vec![],
        user_account_id,
        new_tool_initial_cards: Default::default(),
    }
}

fn runtime_card(card_id: CardId, parent_ids: Vec<CardId>) -> StoredCard {
    StoredCard::Concrete(Card {
        card_id,
        parent_ids,
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::new(1_700_000_000, 123_456_789).unwrap(),
        expires_at: Some(jiff::Timestamp::new(1_800_000_000, 987_654_321).unwrap()),
        system_card: false,
        managed_by: None,
    })
}

fn runtime_card_provenance() -> CardManagedByRuntimeDerived {
    CardManagedByRuntimeDerived {
        environment_id: EnvironmentId::new(),
        agent_id: AgentId::from_parts(7, 3),
        invocation_key: InvocationId(uuid::Uuid::from_u128(1)),
        oplog_index: OplogIndex::from_u64(42),
    }
}

fn package_test_config(wasm: String) -> golem_package::PackageConfig {
    use golem_common::model::agent::ExtractedComponentMetadata;
    use golem_common::model::component::ComponentName;
    use golem_package::{PackageComponent, PackageConfig, PackageIdentity};

    PackageConfig {
        application: "test".into(),
        package: PackageIdentity {
            name: "my-package".into(),
            version: "2.4.1".into(),
            calls: Default::default(),
        },
        components: [(
            ComponentName("example".into()),
            PackageComponent {
                wasm,
                metadata: ExtractedComponentMetadata {
                    oplog_processor_config: None,
                    agent_types: vec![],
                    tools: vec![],
                    tool_middlewares: vec![],
                },
                provision: Default::default(),
                agents: Default::default(),
                tools: Default::default(),
                tool_middlewares: Default::default(),
            },
        )]
        .into(),
    }
}

pub async fn package_version_repository_contract(deps: &Deps) {
    use futures::StreamExt;
    use golem_registry_service::repo::package::{
        DbPackageRepo, InsertPackageVersionError, NewPackageVersion, PackageRepo,
        StoredPackageArchive,
    };
    use sha2::{Digest, Sha256};

    deps.setup().await;
    let publisher = deps.create_account().await.revision.account_id;
    let other = deps.create_account().await.revision.account_id;
    let repo: Box<dyn PackageRepo> = match &deps.test_db {
        TestDb::Postgres(pool) => Box::new(DbPackageRepo::new(pool.clone())),
        TestDb::Sqlite(pool) => Box::new(DbPackageRepo::new(pool.clone())),
    };
    let mut layers = std::collections::BTreeMap::new();
    let wasm = golem_package::add_blob(&mut layers, golem_package::WASM, vec![1, 2, 3]);
    let config = package_test_config(wasm.digest);
    let (manifest_digest, bytes) = golem_package::pack(&config, &layers).unwrap();
    let bytes = bytes::Bytes::from(bytes);
    let archive_digest = format!("sha256:{:x}", Sha256::digest(&bytes));
    let input = || futures::stream::iter([Ok(bytes.clone())]).boxed();
    let storage = deps.blob_storage.as_ref();
    assert!(
        StoredPackageArchive::store(storage, &archive_digest, &archive_digest, input())
            .await
            .is_err()
    );
    assert!(
        storage
            .read_published_blob(&archive_digest)
            .await
            .unwrap()
            .is_none()
    );
    let archive = StoredPackageArchive::store(storage, &archive_digest, &manifest_digest, input())
        .await
        .unwrap();
    let mut version = NewPackageVersion {
        package_path: format!("/test-{publisher}/my-package"),
        publisher_account_id: publisher,
        version: "2.4.1".to_string(),
        description: Some("Example package".to_string()),
        callables: vec!["first".to_string(), "second".to_string()],
    };
    assert!(
        repo.get_version(&version.package_path, &version.version)
            .await
            .unwrap()
            .is_none()
    );
    repo.insert_version(&version, &archive).await.unwrap();
    let stored = repo
        .get_version(&version.package_path, &version.version)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.publisher_account_id, publisher);
    assert_eq!(stored.manifest_digest, manifest_digest);
    assert_eq!(stored.archive_digest, archive_digest);
    assert_eq!(stored.description, version.description);
    assert_eq!(stored.callables.0, version.callables);
    assert_eq!(stored.lifecycle, 0);

    version.description = None;
    let duplicate = repo.insert_version(&version, &archive).await.unwrap_err();
    assert!(matches!(duplicate, InsertPackageVersionError::Repo(err) if err.is_unique_violation()));
    assert_eq!(
        repo.get_version(&version.package_path, &version.version)
            .await
            .unwrap(),
        Some(stored)
    );
    version.version = "2.5.0".to_string();
    version.publisher_account_id = other;
    assert!(matches!(
        repo.insert_version(&version, &archive).await,
        Err(InsertPackageVersionError::PublisherMismatch)
    ));
    assert!(
        repo.get_version(&version.package_path, &version.version)
            .await
            .unwrap()
            .is_none()
    );
    version.publisher_account_id = publisher;
    repo.insert_version(&version, &archive).await.unwrap();
}

#[test_r::test]
async fn published_package_streams_large_oci_archive() {
    use futures::{StreamExt, TryStreamExt};
    use golem_registry_service::repo::package::StoredPackageArchive;
    use golem_service_base::storage::blob::{BLOB_STREAM_CHUNK_SIZE, BlobStorage, fs};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::io::{Read, Seek};
    use tokio_util::io::ReaderStream;

    fn append(archive: &mut tar::Builder<std::fs::File>, path: &str, size: u64, data: impl Read) {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o644);
        header.set_size(size);
        archive.append_data(&mut header, path, data).unwrap();
    }

    fn descriptor(media_type: &str, digest: &str, size: u64) -> serde_json::Value {
        json!({"mediaType": media_type, "digest": digest, "size": size})
    }

    fn blob_path(digest: &str) -> String {
        format!("blobs/sha256/{}", digest.strip_prefix("sha256:").unwrap())
    }

    fn canonical_bytes(mut value: serde_json::Value) -> Vec<u8> {
        value.sort_all_objects();
        serde_json::to_vec(&value).unwrap()
    }

    const PAYLOAD_SIZE: u64 = 256 * 1024 * 1024;
    // An empty Wasm module with one custom section named `x` and a 256 MiB payload.
    let wasm_header = b"\0asm\x01\0\0\0\0\x82\x80\x80\x80\x01\x01x";
    let wasm = || {
        wasm_header
            .as_slice()
            .chain(std::io::repeat(b'J').take(PAYLOAD_SIZE))
    };
    let mut hash = Sha256::new();
    let wasm_size = std::io::copy(&mut wasm(), &mut hash).unwrap();
    let wasm_digest = format!("sha256:{:x}", hash.finalize());

    let config = canonical_bytes(json!(package_test_config(wasm_digest.clone())));
    let config_digest = format!("sha256:{:x}", Sha256::digest(&config));
    let manifest_type = "application/vnd.oci.image.manifest.v1+json";
    let manifest = canonical_bytes(json!({
        "schemaVersion": 2,
        "mediaType": manifest_type,
        "artifactType": "application/vnd.golem.package.v1",
        "config": descriptor("application/vnd.golem.package.config.v1+json", &config_digest, config.len() as u64),
        "layers": [descriptor(golem_package::WASM, &wasm_digest, wasm_size)],
    }));
    let manifest_digest = format!("sha256:{:x}", Sha256::digest(&manifest));
    let index = canonical_bytes(json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [descriptor(manifest_type, &manifest_digest, manifest.len() as u64)],
    }));

    let root = tempfile::tempdir().unwrap();
    let mut fixture = tar::Builder::new(tempfile::tempfile_in(root.path()).unwrap());
    append(&mut fixture, &blob_path(&wasm_digest), wasm_size, wasm());
    for (path, contents) in [
        (blob_path(&config_digest), config.as_slice()),
        (blob_path(&manifest_digest), manifest.as_slice()),
        ("index.json".into(), index.as_slice()),
        (
            "oci-layout".into(),
            br#"{"imageLayoutVersion":"1.0.0"}"#.as_slice(),
        ),
    ] {
        append(&mut fixture, &path, contents.len() as u64, contents);
    }
    let mut fixture = fixture.into_inner().unwrap();
    fixture.rewind().unwrap();
    let mut hash = Sha256::new();
    std::io::copy(&mut fixture, &mut hash).unwrap();
    let archive_digest = format!("sha256:{:x}", hash.finalize());
    fixture.rewind().unwrap();

    let storage = fs::FileSystemBlobStorage::new(root.path()).await.unwrap();
    let input =
        ReaderStream::with_capacity(tokio::fs::File::from_std(fixture), BLOB_STREAM_CHUNK_SIZE)
            .map_err(anyhow::Error::from)
            .boxed();
    StoredPackageArchive::store(&storage, &archive_digest, &manifest_digest, input)
        .await
        .unwrap();
    let mut output = storage
        .read_published_blob(&archive_digest)
        .await
        .unwrap()
        .unwrap();
    let mut hash = Sha256::new();
    while let Some(chunk) = output.try_next().await.unwrap() {
        assert!(chunk.len() <= BLOB_STREAM_CHUNK_SIZE);
        hash.update(chunk);
    }
    assert_eq!(format!("sha256:{:x}", hash.finalize()), archive_digest);
}

pub async fn test_runtime_card_creation_is_idempotent_and_rejects_conflicts(deps: &Deps) {
    let services = environment_service_deps(deps);
    let parent_ids = vec![CardId::new(), CardId::new()];
    let provenance = runtime_card_provenance();
    for parent_id in &parent_ids {
        services
            .card_service
            .create_runtime_card(
                runtime_card(*parent_id, Vec::new()),
                provenance.clone(),
                &AuthCtx::System,
            )
            .await
            .unwrap();
    }

    let card_id = CardId::new();
    let card = runtime_card(card_id, parent_ids.clone());

    let created = services
        .card_service
        .create_runtime_card(card.clone(), provenance.clone(), &AuthCtx::System)
        .await
        .unwrap();
    let retried_from_original_request = services
        .card_service
        .create_runtime_card(card.clone(), provenance.clone(), &AuthCtx::System)
        .await
        .unwrap();
    let retried = services
        .card_service
        .create_runtime_card(created.clone(), provenance.clone(), &AuthCtx::System)
        .await
        .unwrap();
    let mut reordered = card.clone().into_concrete().unwrap();
    reordered.parent_ids.reverse();
    let retried_with_reordered_parents = services
        .card_service
        .create_runtime_card(reordered.into(), provenance.clone(), &AuthCtx::System)
        .await
        .unwrap();

    assert_eq!(created, retried_from_original_request);
    assert_eq!(created, retried);
    assert_eq!(created, retried_with_reordered_parents);
    let mut conflicting = card.clone().into_concrete().unwrap();
    conflicting.expires_at = None;
    assert!(matches!(
        services
            .card_service
            .create_runtime_card(conflicting.into(), provenance.clone(), &AuthCtx::System)
            .await,
        Err(CardError::RuntimeCardConflict(id)) if id == card_id
    ));

    assert_eq!(
        services
            .card_service
            .revoke_card(card_id, &AuthCtx::System)
            .await
            .unwrap(),
        vec![card_id]
    );
    assert!(matches!(
        services
            .card_service
            .create_runtime_card(card, provenance, &AuthCtx::System)
            .await,
        Err(CardError::RuntimeCardRevoked(id)) if id == card_id
    ));
}

pub async fn test_runtime_card_creation_rejects_system_cards(deps: &Deps) {
    let services = environment_service_deps(deps);
    let card_id = CardId::new();
    let mut card = runtime_card(card_id, Vec::new()).into_concrete().unwrap();
    card.system_card = true;

    assert!(matches!(
        services
            .card_service
            .create_runtime_card(card.into(), runtime_card_provenance(), &AuthCtx::System)
            .await
            .unwrap_err(),
        CardError::RuntimeCardCannotBeSystemCard
    ));
}

/// The table has one row, so `repo` needs a database or schema that no other test uses.
pub async fn test_installation_golem_issuer_is_stored_once(repo: &dyn InstallationRepo) {
    assert_eq!(repo.get().await.unwrap(), None);

    let stored = repo
        .store_golem_issuer_if_absent("urn:golem:issuer:2f0d5c3e-6a41-4f6b-9d7e-8c1a3b5e7f90")
        .await
        .unwrap();
    assert_eq!(
        stored.golem_issuer,
        "urn:golem:issuer:2f0d5c3e-6a41-4f6b-9d7e-8c1a3b5e7f90"
    );

    // A second value does not replace the first one, and the caller gets the stored value.
    let second = repo
        .store_golem_issuer_if_absent("https://id.acme.example")
        .await
        .unwrap();
    assert_eq!(second, stored);
    assert_eq!(repo.get().await.unwrap(), Some(stored));
}

/// One request makes one decision and writes one audit record: the revoke of an API token.
pub async fn test_an_api_token_revoke_writes_one_audit_record(deps: &Deps) {
    use golem_common::model::card::owner::AccountOwnerPattern;
    use golem_common::model::card::{
        AccountTokenResourcePattern, AccountTokenVerb, ClassPermissionTarget, EffectiveSurface,
        GrantSurface, PermissionTarget,
    };
    use golem_registry_service::repo::token::{DbTokenRepo, TokenRepo};
    use golem_registry_service::services::token::TokenService;

    let account = deps.create_account().await;
    let account_id = AccountId(account.revision.account_id);
    let token_repo: Arc<dyn TokenRepo> = match &deps.test_db {
        TestDb::Postgres(pool) => Arc::new(DbTokenRepo::new(pool.clone())),
        TestDb::Sqlite(pool) => Arc::new(DbTokenRepo::new(pool.clone())),
    };
    let (decisions, sink) = crate::repo::recording_decisions();
    let tokens = TokenService::new(
        token_repo,
        deps.account_service(),
        deps.test_registry_change_notifier(),
        decisions,
    );
    let token = tokens
        .create(
            account_id,
            Timestamp::now() + jiff::SignedDuration::from_hours(24),
            &AuthCtx::System,
        )
        .await
        .unwrap();
    // A caller that may view and revoke the account's tokens.
    let token_grant = |verb| {
        PermissionTarget::AccountToken(ClassPermissionTarget {
            verb: Some(verb),
            owner: AccountOwnerPattern::Account {
                account: AccountEmail::new(account.revision.email.clone()),
            },
            resource: AccountTokenResourcePattern::Any,
        })
    };
    let auth = AuthCtx::agent_with_effective_surface(
        AccountId::new(),
        AccountEmail::new("revoker@example.com"),
        EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: vec![GrantSurface {
                positive: vec![
                    token_grant(AccountTokenVerb::View),
                    token_grant(AccountTokenVerb::Delete),
                ],
                negative: Vec::new(),
            }],
            upper: Vec::new(),
        },
    );

    tokens.delete(token.id, &auth).await.unwrap();

    let records = sink.records();
    assert!(records.len() == 1, "{records:?}");
}

/// A revoke whose audit record cannot be written is not a refusal: it answers that the audit is
/// unavailable, and the token stays.
pub async fn test_an_api_token_revoke_whose_record_cannot_be_written_is_unavailable(deps: &Deps) {
    use golem_common::model::card::owner::AccountOwnerPattern;
    use golem_common::model::card::{
        AccountTokenResourcePattern, AccountTokenVerb, ClassPermissionTarget, EffectiveSurface,
        GrantSurface, PermissionTarget,
    };
    use golem_registry_service::repo::token::{DbTokenRepo, TokenRepo};
    use golem_registry_service::services::token::{TokenError, TokenService};

    let account = deps.create_account().await;
    let account_id = AccountId(account.revision.account_id);
    let token_repo: Arc<dyn TokenRepo> = match &deps.test_db {
        TestDb::Postgres(pool) => Arc::new(DbTokenRepo::new(pool.clone())),
        TestDb::Sqlite(pool) => Arc::new(DbTokenRepo::new(pool.clone())),
    };
    let tokens = TokenService::new(
        token_repo.clone(),
        deps.account_service(),
        deps.test_registry_change_notifier(),
        crate::repo::failing_decisions(),
    );
    let token = tokens
        .create(
            account_id,
            Timestamp::now() + jiff::SignedDuration::from_hours(24),
            &AuthCtx::System,
        )
        .await
        .unwrap();
    // A caller that may view and revoke the account's tokens.
    let token_grant = |verb| {
        PermissionTarget::AccountToken(ClassPermissionTarget {
            verb: Some(verb),
            owner: AccountOwnerPattern::Account {
                account: AccountEmail::new(account.revision.email.clone()),
            },
            resource: AccountTokenResourcePattern::Any,
        })
    };
    let auth = AuthCtx::agent_with_effective_surface(
        AccountId::new(),
        AccountEmail::new("revoker@example.com"),
        EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: vec![GrantSurface {
                positive: vec![
                    token_grant(AccountTokenVerb::View),
                    token_grant(AccountTokenVerb::Delete),
                ],
                negative: Vec::new(),
            }],
            upper: Vec::new(),
        },
    );

    let error = tokens.delete(token.id, &auth).await.unwrap_err();

    let_assert!(TokenError::Unauthorized(AuthorizationError::AuditUnavailable(_)) = error);
    assert!(token_repo.get_by_id(token.id.0).await.unwrap().is_some());
}

/// One request makes one decision and writes one audit record: the creation of an account.
pub async fn test_an_account_create_writes_one_audit_record(deps: &Deps) {
    use golem_common::model::account::AccountCreation;
    use golem_common::model::card::owner::EmptyOwnerPattern;
    use golem_common::model::card::{
        ClassPermissionTarget, EffectiveSurface, GrantSurface, PermissionTarget,
        SystemResourcePattern, SystemVerb,
    };

    let (decisions, sink) = crate::repo::recording_decisions();
    let accounts = deps.account_service_with_decisions(decisions);
    // A caller that may create accounts.
    let auth = AuthCtx::agent_with_effective_surface(
        AccountId::new(),
        AccountEmail::new("creator@example.com"),
        EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: vec![GrantSurface {
                positive: vec![PermissionTarget::System(ClassPermissionTarget {
                    verb: Some(SystemVerb::CreateAccount),
                    owner: EmptyOwnerPattern,
                    resource: SystemResourcePattern,
                })],
                negative: Vec::new(),
            }],
            upper: Vec::new(),
        },
    );

    accounts
        .create(
            AccountCreation {
                name: "Count".to_string(),
                email: AccountEmail::new(format!("count-{}@golem", Uuid::new_v4())),
                roles: Vec::new(),
            },
            &auth,
        )
        .await
        .unwrap();

    let records = sink.records();
    assert!(records.len() == 1, "{records:?}");
}

/// An account with three API tokens, and the token service that decides with `decisions`.
async fn token_listing_fixture(
    deps: &Deps,
    decisions: golem_registry_service::services::decision::Decisions,
) -> (
    AccountId,
    AccountEmail,
    Vec<golem_common::model::auth::TokenId>,
    golem_registry_service::services::token::TokenService,
) {
    use golem_registry_service::repo::token::{DbTokenRepo, TokenRepo};
    use golem_registry_service::services::token::TokenService;

    let account = deps.create_account().await;
    let account_id = AccountId(account.revision.account_id);
    let token_repo: Arc<dyn TokenRepo> = match &deps.test_db {
        TestDb::Postgres(pool) => Arc::new(DbTokenRepo::new(pool.clone())),
        TestDb::Sqlite(pool) => Arc::new(DbTokenRepo::new(pool.clone())),
    };
    let tokens = TokenService::new(
        token_repo,
        deps.account_service(),
        deps.test_registry_change_notifier(),
        decisions,
    );
    let mut ids = Vec::new();
    for _ in 0..3 {
        let token = tokens
            .create(
                account_id,
                Timestamp::now() + jiff::SignedDuration::from_hours(24),
                &AuthCtx::System,
            )
            .await
            .unwrap();
        ids.push(token.id);
    }
    (
        account_id,
        AccountEmail::new(account.revision.email.clone()),
        ids,
        tokens,
    )
}

/// A caller that may view the account of `account` and the API tokens that `tokens` names.
fn token_lister(
    account: &AccountEmail,
    tokens: golem_common::model::card::AccountTokenResourcePattern,
) -> AuthCtx {
    use golem_common::model::card::owner::AccountOwnerPattern;
    use golem_common::model::card::{
        AccountResourcePattern, AccountTokenVerb, AccountVerb, ClassPermissionTarget,
        EffectiveSurface, GrantSurface, PermissionTarget,
    };

    let owner = AccountOwnerPattern::Account {
        account: account.clone(),
    };
    AuthCtx::agent_with_effective_surface(
        AccountId::new(),
        AccountEmail::new("lister@example.com"),
        EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: vec![GrantSurface {
                positive: vec![
                    PermissionTarget::Account(ClassPermissionTarget {
                        verb: Some(AccountVerb::View),
                        owner: owner.clone(),
                        resource: AccountResourcePattern,
                    }),
                    PermissionTarget::AccountToken(ClassPermissionTarget {
                        verb: Some(AccountTokenVerb::View),
                        owner,
                        resource: tokens,
                    }),
                ],
                negative: Vec::new(),
            }],
            upper: Vec::new(),
        },
    )
}

/// The operation and the outcome of each audit record, in order.
fn record_outcomes(sink: &crate::repo::RecordingAuditSink) -> Vec<(String, String)> {
    sink.records()
        .iter()
        .map(|record| {
            (
                record.operation.to_string(),
                record.outcome.label().to_string(),
            )
        })
        .collect()
}

/// A listing of API tokens writes one record of the listing, and none for its rows.
pub async fn test_a_token_listing_writes_one_listing_record(deps: &Deps) {
    use golem_common::model::card::AccountTokenResourcePattern;

    let (decisions, sink) = crate::repo::recording_decisions();
    let (account_id, account, _, tokens) = token_listing_fixture(deps, decisions).await;

    let listed = tokens
        .list_in_account(
            account_id,
            &token_lister(&account, AccountTokenResourcePattern::Any),
        )
        .await
        .unwrap();

    assert!(listed.len() == 3);
    let outcomes = record_outcomes(&sink);
    assert!(
        outcomes == vec![("list-api-tokens".to_string(), "allowed".to_string())],
        "{outcomes:?}"
    );
}

/// A caller that may view only one of the account's tokens gets that row. The hidden rows are
/// not denials: the listing writes its one record and nothing for them.
pub async fn test_a_narrowed_token_listing_hides_rows_without_a_record(deps: &Deps) {
    use golem_common::model::card::AccountTokenResourcePattern;

    let (decisions, sink) = crate::repo::recording_decisions();
    let (account_id, account, ids, tokens) = token_listing_fixture(deps, decisions).await;

    let listed = tokens
        .list_in_account(
            account_id,
            &token_lister(&account, AccountTokenResourcePattern::Token(ids[0])),
        )
        .await
        .unwrap();

    assert!(listed.iter().map(|token| token.id).collect::<Vec<_>>() == vec![ids[0]]);
    let outcomes = record_outcomes(&sink);
    assert!(
        outcomes == vec![("list-api-tokens".to_string(), "allowed".to_string())],
        "{outcomes:?}"
    );
}

/// An environment with two agent secrets, and the secret service that decides with `decisions`.
struct SecretListingFixture {
    environment: golem_common::model::environment::Environment,
    paths: Vec<CanonicalAgentSecretPath>,
    secrets: golem_registry_service::services::agent_secret::AgentSecretService,
}

async fn secret_listing_fixture(
    deps: &Deps,
    decisions: golem_registry_service::services::decision::Decisions,
) -> SecretListingFixture {
    use golem_registry_service::repo::agent_secret::{AgentSecretRepo, DbAgentSecretRepo};
    use golem_registry_service::services::agent_secret::AgentSecretService;

    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let environment_id = EnvironmentId(env.revision.environment_id);
    let paths = ["first", "second"]
        .map(|name| CanonicalAgentSecretPath(vec![format!("{name}-{}", new_repo_uuid())]))
        .to_vec();
    for path in &paths {
        let _ = deps
            .agent_secret_repo
            .create(AgentSecretCreationRecord::new(
                AgentSecretId::new(),
                environment_id,
                AgentSecretOwner::Environment,
                path.clone(),
                SchemaGraph::empty(),
                None,
                vec![],
                AccountId(owner.revision.account_id),
            ))
            .await
            .unwrap();
    }
    let services = environment_service_deps(deps);
    let environment = services
        .environment_service
        .get(environment_id, false, &AuthCtx::System)
        .await
        .unwrap();
    let repo: Arc<dyn AgentSecretRepo> = match &deps.test_db {
        TestDb::Postgres(pool) => Arc::new(DbAgentSecretRepo::logged(pool.clone())),
        TestDb::Sqlite(pool) => Arc::new(DbAgentSecretRepo::logged(pool.clone())),
    };
    let secrets = AgentSecretService::new(
        repo,
        services.environment_service.clone(),
        deps.test_registry_change_notifier(),
        decisions,
    );
    SecretListingFixture {
        environment,
        paths,
        secrets,
    }
}

/// A caller that may view the agent secrets of `environment` at `paths`.
fn secret_lister(
    environment: &golem_common::model::environment::Environment,
    paths: &[&CanonicalAgentSecretPath],
) -> AuthCtx {
    use golem_common::model::card::{
        ClassPermissionTarget, EffectiveSurface, EnvironmentAgentSecretKeyPathPattern,
        EnvironmentAgentSecretKeySegmentPattern, EnvironmentAgentSecretResourcePattern,
        EnvironmentAgentSecretVerb, GrantSurface, PermissionTarget,
    };

    let positive = paths
        .iter()
        .map(|path| {
            PermissionTarget::EnvironmentAgentSecret(ClassPermissionTarget {
                verb: Some(EnvironmentAgentSecretVerb::View),
                owner: EnvironmentOwnerPattern::Environment {
                    account: environment.owner_account_email.clone(),
                    application: environment.application_name.clone(),
                    environment: environment.name.clone(),
                },
                resource: EnvironmentAgentSecretResourcePattern::Key(
                    EnvironmentAgentSecretKeyPathPattern {
                        segments: path
                            .0
                            .iter()
                            .cloned()
                            .map(EnvironmentAgentSecretKeySegmentPattern::Literal)
                            .collect(),
                    },
                ),
            })
        })
        .collect();
    AuthCtx::agent_with_effective_surface(
        AccountId::new(),
        AccountEmail::new("secret-lister@example.com"),
        EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: vec![GrantSurface {
                positive,
                negative: Vec::new(),
            }],
            upper: Vec::new(),
        },
    )
}

/// A listing of agent secrets hands out each secret's value, so it writes one record for each
/// secret that it returns, and none for a secret that the caller may not see.
pub async fn test_a_secret_listing_records_only_the_returned_rows(deps: &Deps) {
    let (decisions, sink) = crate::repo::recording_decisions();
    let fixture = secret_listing_fixture(deps, decisions).await;
    let view = ("view-secret".to_string(), "allowed".to_string());

    let all = fixture
        .secrets
        .list_in_fetched_environment(
            &fixture.environment,
            &secret_lister(
                &fixture.environment,
                &[&fixture.paths[0], &fixture.paths[1]],
            ),
        )
        .await
        .unwrap();
    assert!(all.len() == 2);
    let outcomes = record_outcomes(&sink);
    assert!(outcomes == vec![view.clone(), view.clone()], "{outcomes:?}");

    let narrowed = fixture
        .secrets
        .list_in_fetched_environment(
            &fixture.environment,
            &secret_lister(&fixture.environment, &[&fixture.paths[0]]),
        )
        .await
        .unwrap();
    assert!(
        narrowed
            .iter()
            .map(|secret| &secret.path)
            .collect::<Vec<_>>()
            == vec![&fixture.paths[0]]
    );
    let outcomes = record_outcomes(&sink);
    assert!(outcomes[2..] == [view], "{outcomes:?}");
}

/// A listing whose record cannot be written answers that the audit is unavailable.
pub async fn test_a_listing_whose_record_cannot_be_written_is_unavailable(deps: &Deps) {
    use golem_common::model::card::AccountTokenResourcePattern;
    use golem_registry_service::services::agent_secret::AgentSecretError;
    use golem_registry_service::services::token::TokenError;

    let (account_id, account, _, tokens) =
        token_listing_fixture(deps, crate::repo::failing_decisions()).await;
    let error = tokens
        .list_in_account(
            account_id,
            &token_lister(&account, AccountTokenResourcePattern::Any),
        )
        .await
        .unwrap_err();
    let_assert!(TokenError::Unauthorized(AuthorizationError::AuditUnavailable(_)) = error);

    let fixture = secret_listing_fixture(deps, crate::repo::failing_decisions()).await;
    let error = fixture
        .secrets
        .list_in_fetched_environment(
            &fixture.environment,
            &secret_lister(
                &fixture.environment,
                &[&fixture.paths[0], &fixture.paths[1]],
            ),
        )
        .await
        .unwrap_err();
    let_assert!(AgentSecretError::Unauthorized(AuthorizationError::AuditUnavailable(_)) = error);
}

/// A control whose audit record cannot be written must not run: the revoke answers that the
/// audit is unavailable, and the card stays.
pub async fn test_card_revoke_whose_record_cannot_be_written_is_unavailable_and_keeps_the_card(
    deps: &Deps,
) {
    use golem_common::model::card::owner::AccountOwnerPattern;
    use golem_common::model::card::{
        CardResourcePattern, CardVerb, ClassPermissionTarget, EffectiveSurface, GrantSurface,
        PermissionTarget,
    };

    let services =
        environment_service_deps_with_card_decisions(deps, Some(crate::repo::failing_decisions()));
    let account = deps.create_account().await;
    let application = deps.create_application(account.revision.account_id).await;
    let environment = deps.create_env(application.revision.application_id).await;
    let card_id = CardId::new();
    services
        .card_service
        .create_runtime_card(
            runtime_card(card_id, Vec::new()),
            CardManagedByRuntimeDerived {
                environment_id: EnvironmentId(environment.revision.environment_id),
                ..runtime_card_provenance()
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();
    // A caller that may revoke the cards of the environment's owner.
    let auth = AuthCtx::agent_with_effective_surface(
        AccountId::new(),
        AccountEmail::new("revoker@example.com"),
        EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: vec![GrantSurface {
                positive: vec![PermissionTarget::Card(ClassPermissionTarget {
                    verb: Some(CardVerb::Revoke),
                    owner: AccountOwnerPattern::Account {
                        account: AccountEmail::new(application.account_email.clone()),
                    },
                    resource: CardResourcePattern::Any,
                })],
                negative: Vec::new(),
            }],
            upper: Vec::new(),
        },
    );

    let error = services
        .card_service
        .revoke_card(card_id, &auth)
        .await
        .unwrap_err();

    let_assert!(CardError::Unauthorized(AuthorizationError::AuditUnavailable(_)) = error);
    let card_repo: Arc<dyn CardRepo> = match &deps.test_db {
        TestDb::Postgres(pool) => Arc::new(DbCardRepo::new(pool.clone())),
        TestDb::Sqlite(pool) => Arc::new(DbCardRepo::new(pool.clone())),
    };
    assert!(card_repo.get(card_id).await.unwrap().is_some());
}

pub async fn test_runtime_card_creation_requires_system_auth(deps: &Deps) {
    let services = environment_service_deps(deps);
    let auth = AuthCtx::agent_with_effective_surface(
        AccountId::new(),
        golem_common::model::account::AccountEmail::new("runtime-card-test@example.com"),
        Default::default(),
    );

    assert!(matches!(
        services
            .card_service
            .create_runtime_card(
                runtime_card(CardId::new(), Vec::new()),
                runtime_card_provenance(),
                &auth,
            )
            .await
            .unwrap_err(),
        CardError::Unauthorized(AuthorizationError::SystemOnlyActionNotAllowed(_))
    ));
}

pub async fn test_runtime_card_parent_integrity(deps: &Deps) {
    let services = environment_service_deps(deps);
    let card_repo: Arc<dyn CardRepo> = match &deps.test_db {
        TestDb::Postgres(pool) => Arc::new(DbCardRepo::new(pool.clone())),
        TestDb::Sqlite(pool) => Arc::new(DbCardRepo::new(pool.clone())),
    };
    let provenance = runtime_card_provenance();
    let parent_ids = (0..4).map(|_| CardId::new()).collect::<Vec<_>>();

    for parent_id in &parent_ids {
        services
            .card_service
            .create_runtime_card(
                runtime_card(*parent_id, Vec::new()),
                provenance.clone(),
                &AuthCtx::System,
            )
            .await
            .unwrap();
    }

    let first_child_id = CardId::new();
    services
        .card_service
        .create_runtime_card(
            runtime_card(first_child_id, vec![parent_ids[0], parent_ids[1]]),
            provenance.clone(),
            &AuthCtx::System,
        )
        .await
        .unwrap();
    let second_child_id = CardId::new();
    services
        .card_service
        .create_runtime_card(
            runtime_card(second_child_id, vec![parent_ids[2], parent_ids[3]]),
            provenance.clone(),
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let notifier = deps.test_registry_change_notifier();
    let first_deleted = card_repo
        .delete(parent_ids[0])
        .await
        .unwrap()
        .signal_new_events_available(notifier.as_ref());
    let second_deleted = card_repo
        .delete(parent_ids[3])
        .await
        .unwrap()
        .signal_new_events_available(notifier.as_ref());
    assert!(first_deleted.contains(&first_child_id));
    assert!(second_deleted.contains(&second_child_id));

    let rejected_card_id = CardId::new();
    let error = services
        .card_service
        .create_runtime_card(
            runtime_card(rejected_card_id, vec![parent_ids[1], parent_ids[3]]),
            provenance,
            &AuthCtx::System,
        )
        .await
        .unwrap_err();
    assert!(matches!(error, CardError::CardNotFound(id) if id == parent_ids[3]));
    assert!(card_repo.get(rejected_card_id).await.unwrap().is_none());
    assert!(card_repo.get(parent_ids[1]).await.unwrap().is_some());

    let self_parented_card_id = CardId::new();
    let error = services
        .card_service
        .create_runtime_card(
            runtime_card(self_parented_card_id, vec![self_parented_card_id]),
            runtime_card_provenance(),
            &AuthCtx::System,
        )
        .await
        .unwrap_err();
    assert!(matches!(error, CardError::CardNotFound(id) if id == self_parented_card_id));
    assert!(
        card_repo
            .get(self_parented_card_id)
            .await
            .unwrap()
            .is_none()
    );

    let expired_parent_id = CardId::new();
    let mut expired_parent = runtime_card(expired_parent_id, Vec::new())
        .into_concrete()
        .unwrap();
    expired_parent.expires_at = Some(jiff::Timestamp::new(1_600_000_000, 0).unwrap());
    services
        .card_service
        .create_runtime_card(
            expired_parent.into(),
            runtime_card_provenance(),
            &AuthCtx::System,
        )
        .await
        .unwrap();
    let child_of_expired_parent = CardId::new();
    assert!(matches!(
        services
            .card_service
            .create_runtime_card(
                runtime_card(child_of_expired_parent, vec![expired_parent_id]),
                runtime_card_provenance(),
                &AuthCtx::System,
            )
            .await,
        Err(CardError::CardNotFound(id)) if id == expired_parent_id
    ));
    assert!(
        card_repo
            .get(child_of_expired_parent)
            .await
            .unwrap()
            .is_none()
    );
}

pub async fn test_card_dag_traversal_deduplicates_diamonds(deps: &Deps) {
    let services = environment_service_deps(deps);
    let card_repo: Arc<dyn CardRepo> = match &deps.test_db {
        TestDb::Postgres(pool) => Arc::new(DbCardRepo::new(pool.clone())),
        TestDb::Sqlite(pool) => Arc::new(DbCardRepo::new(pool.clone())),
    };
    let provenance = runtime_card_provenance();
    let root = CardId::new();
    let left = CardId::new();
    let right = CardId::new();
    let leaf = CardId::new();

    for (card_id, parent_ids) in [
        (root, Vec::new()),
        (left, vec![root]),
        (right, vec![root]),
        (leaf, vec![left, right]),
    ] {
        services
            .card_service
            .create_runtime_card(
                runtime_card(card_id, parent_ids),
                provenance.clone(),
                &AuthCtx::System,
            )
            .await
            .unwrap();
    }

    let sorted = |mut card_ids: Vec<CardId>| {
        card_ids.sort_unstable();
        card_ids
    };
    let all = sorted(vec![root, left, right, leaf]);

    assert_eq!(
        card_repo.ancestor_ids_including_self(leaf).await.unwrap(),
        all
    );
    assert_eq!(
        card_repo.descendant_ids_including_self(root).await.unwrap(),
        all
    );
    assert_eq!(
        card_repo.descendant_ids_including_self(left).await.unwrap(),
        sorted(vec![left, leaf])
    );
    assert_eq!(
        card_repo.ancestor_ids_including_self(root).await.unwrap(),
        vec![root]
    );

    let missing = CardId::new();
    assert!(
        card_repo
            .ancestor_ids_including_self(missing)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        card_repo
            .descendant_ids_including_self(missing)
            .await
            .unwrap()
            .is_empty()
    );
}

pub async fn test_card_dag_revoke_transaction_rolls_back_atomically(deps: &Deps) {
    let services = environment_service_deps(deps);
    let card_repo: Arc<dyn CardRepo> = match &deps.test_db {
        TestDb::Postgres(pool) => Arc::new(DbCardRepo::new(pool.clone())),
        TestDb::Sqlite(pool) => Arc::new(DbCardRepo::new(pool.clone())),
    };
    let provenance = runtime_card_provenance();
    let root = CardId::new();
    let left = CardId::new();
    let right = CardId::new();
    let leaf = CardId::new();
    let cards = [
        runtime_card(root, Vec::new()),
        runtime_card(left, vec![root]),
        runtime_card(right, vec![root]),
        runtime_card(leaf, vec![left, right]),
    ];

    for card in &cards {
        services
            .card_service
            .create_runtime_card(card.clone(), provenance.clone(), &AuthCtx::System)
            .await
            .unwrap();
    }

    let baseline = deps
        .registry_change_repo
        .get_latest_event_id()
        .await
        .unwrap()
        .unwrap_or(ChangeEventId(0));
    let deleted = match &deps.test_db {
        TestDb::Postgres(pool) => {
            let mut tx = pool
                .with_rw("test", "rollback_card_dag_revoke")
                .begin()
                .await
                .unwrap();
            let deleted = DbCardRepo::<PostgresPool>::delete_tree_in_tx(&mut tx, root)
                .await
                .unwrap();
            tx.rollback().await.unwrap();
            deleted
        }
        TestDb::Sqlite(pool) => {
            let mut tx = pool
                .with_rw("test", "rollback_card_dag_revoke")
                .begin()
                .await
                .unwrap();
            let deleted = DbCardRepo::<SqlitePool>::delete_tree_in_tx(&mut tx, root)
                .await
                .unwrap();
            tx.rollback().await.unwrap();
            deleted
        }
    };
    let mut expected = vec![root, left, right, leaf];
    expected.sort_unstable();

    assert_eq!(deleted, expected);
    assert_eq!(
        card_repo.existing(expected.clone()).await.unwrap(),
        expected
    );
    let events = deps
        .registry_change_repo
        .get_events_since(baseline, u32::MAX)
        .await
        .unwrap();
    assert!(events.iter().all(|event| {
        !matches!(
            event,
            RegistryChangeEvent::CardRevoked { card_ids, .. }
                if card_ids.iter().any(|card_id| expected.contains(&CardId(*card_id)))
        )
    }));

    for card in cards {
        assert_eq!(
            services
                .card_service
                .create_runtime_card(card.clone(), provenance.clone(), &AuthCtx::System)
                .await
                .unwrap()
                .card_id(),
            card.card_id()
        );
    }
}

/// A card store whose removals return without a fence wait.
fn card_store_v2(deps: &Deps) -> (CardStoreService, GolemIssuer) {
    card_store_v2_with_lease(
        deps,
        &golem_registry_service::config::RegistryLeaseConfig {
            lease_duration: std::time::Duration::ZERO,
            clock_rate_margin: std::time::Duration::ZERO,
            ..Default::default()
        },
    )
}

fn card_store_v2_with_lease(
    deps: &Deps,
    lease: &golem_registry_service::config::RegistryLeaseConfig,
) -> (CardStoreService, GolemIssuer) {
    let issuer = GolemIssuer::generate();
    let repo: Arc<dyn CardStoreRepo> = match &deps.test_db {
        TestDb::Postgres(pool) => Arc::new(DbCardStoreRepo::logged(pool.clone())),
        TestDb::Sqlite(pool) => Arc::new(DbCardStoreRepo::logged(pool.clone())),
    };
    let fence = RegistryChangeFence::new(deps.test_registry_change_notifier(), lease);
    (CardStoreService::new(repo, issuer.clone(), fence), issuer)
}

struct LimitFacts {
    issuer: String,
    accounts: Vec<(AccountId, AccountPath)>,
    environments: Vec<(EnvironmentId, EnvironmentPlace)>,
    agents: Vec<(golem_common::model::AgentId, AgentPlace)>,
}

impl LimitFacts {
    fn new(issuer: &GolemIssuer) -> Self {
        Self {
            issuer: issuer.to_string(),
            accounts: (1..=4)
                .zip(["/acme", "/acme/a", "/acme/a/shop", "/acme/ab"])
                .map(|(id, path)| (AccountId(Uuid::from_u128(id)), path.parse().unwrap()))
                .collect(),
            environments: vec![(
                EnvironmentId(Uuid::from_u128(10)),
                EnvironmentPlace {
                    account: "/acme/a".parse().unwrap(),
                    application: ApplicationName("shop".into()),
                    environment: EnvironmentName("prod".into()),
                },
            )],
            agents: vec![],
        }
    }
}

impl Directory for LimitFacts {
    fn golem_issuer(&self) -> &str {
        &self.issuer
    }
    fn account_path(&self, id: &AccountId) -> Option<AccountPath> {
        self.accounts
            .iter()
            .find(|(key, _)| key == id)
            .map(|(_, value)| value.clone())
    }
    fn environment(&self, id: &EnvironmentId) -> Option<EnvironmentPlace> {
        self.environments
            .iter()
            .find(|(key, _)| key == id)
            .map(|(_, value)| value.clone())
    }
    fn agent(&self, id: &golem_common::model::AgentId) -> Option<AgentPlace> {
        self.agents
            .iter()
            .find(|(key, _)| key == id)
            .map(|(_, value)| value.clone())
    }
    fn entity_owner(&self, _: Class, _: &EntityIdText) -> Option<EntityOwner> {
        None
    }
}

struct LimitAuthorizer(bool);

#[async_trait]
impl Authorizer for LimitAuthorizer {
    async fn decide(&self, _: &AuthorizationRequest) -> Decision {
        if self.0 {
            Decision::Allow(Grantors::default())
        } else {
            Decision::Deny(Denial::Forbidden {
                missing_grant: None,
            })
        }
    }
    async fn filter(&self, _: &AuthorizationRequest, targets: Vec<Target>) -> Vec<Target> {
        targets
    }
    async fn scope(&self, _: &AuthorizationRequest) -> Scope {
        Scope::default()
    }
}

fn limit_store(deps: &Deps, issuer: &GolemIssuer) -> (Arc<dyn LimitRepo>, LimitService) {
    let repo: Arc<dyn LimitRepo> = match &deps.test_db {
        TestDb::Postgres(pool) => Arc::new(DbLimitRepo::logged(pool.clone())),
        TestDb::Sqlite(pool) => Arc::new(DbLimitRepo::logged(pool.clone())),
    };
    (repo.clone(), LimitService::new(repo, issuer.clone()))
}

fn limit_account(issuer: &str, id: u128) -> Principal {
    Principal::Account(AccountPrincipal {
        issuer: issuer.to_string(),
        account_id: AccountId(Uuid::from_u128(id)),
        authentication: AccountAuthentication::ApiToken,
    })
}

fn limit_request(target: &v2::LimitTarget, principal: Principal) -> AuthorizationRequest {
    let (operation, target) = match target {
        v2::LimitTarget::Account(account_id) => (
            CatalogOperation::LimitAccount,
            Target::Account(AccountTarget {
                account_id: *account_id,
            }),
        ),
        v2::LimitTarget::AgentType {
            environment_id,
            agent_type,
        } => (
            CatalogOperation::LimitAgentType,
            Target::AgentType(AgentTypeTarget {
                environment_id: *environment_id,
                agent_type: agent_type.clone(),
            }),
        ),
        v2::LimitTarget::Tool {
            environment_id,
            tool_name,
        } => (
            CatalogOperation::LimitTool,
            Target::Tool(ToolTarget {
                environment_id: *environment_id,
                tool_name: tool_name.clone(),
            }),
        ),
        v2::LimitTarget::Agent {
            agent_id,
            fingerprint,
        } => (
            CatalogOperation::LimitAgent,
            Target::Agent(AgentTarget {
                environment_id: EnvironmentId(Uuid::from_u128(10)),
                agent_type: AgentTypeName("Support".into()),
                agent_id: *agent_id,
                fingerprint: Some(*fingerprint),
            }),
        ),
    };
    AuthorizationRequest::new(
        Caller {
            original: principal.clone(),
            immediate: principal,
            tokens: vec![],
        },
        Operation::single(operation, Resource::None, target).unwrap(),
    )
}

pub async fn test_limit_store_roundtrip_and_target_isolation(deps: &Deps) {
    let issuer = GolemIssuer::generate();
    let (_, store) = limit_store(deps, &issuer);
    let facts = LimitFacts::new(&issuer);
    let targets = [
        v2::LimitTarget::Account(AccountId(Uuid::from_u128(2))),
        v2::LimitTarget::AgentType {
            environment_id: EnvironmentId(Uuid::from_u128(10)),
            agent_type: AgentTypeName("support".into()),
        },
        v2::LimitTarget::AgentType {
            environment_id: EnvironmentId(Uuid::from_u128(11)),
            agent_type: AgentTypeName("support".into()),
        },
        v2::LimitTarget::Tool {
            environment_id: EnvironmentId(Uuid::from_u128(10)),
            tool_name: "support".parse().unwrap(),
        },
        v2::LimitTarget::Tool {
            environment_id: EnvironmentId(Uuid::from_u128(11)),
            tool_name: "support".parse().unwrap(),
        },
    ];
    let mut limits = vec![];
    for (n, target) in targets.iter().enumerate() {
        assert_eq!(store.get(target).await.unwrap(), None);
        let mut grant: v2::Grant = format!("filesystem(?agent) @ * : read : /data/{n}/**")
            .parse()
            .unwrap();
        grant.agent_fingerprints.insert(
            AgentId::from_parts(7, 15),
            AgentFingerprint(Uuid::from_u128(75)),
        );
        let limit = v2::Limit::new(
            target.clone(),
            vec![grant],
            vec![
                format!("filesystem(?agent) @ * : read : /data/{n}/private/**")
                    .parse()
                    .unwrap(),
            ],
        )
        .unwrap();
        let request = limit_request(target, limit_account("https://external.example", 1));
        store
            .set(limit.clone(), &request, &LimitAuthorizer(true), &facts)
            .await
            .unwrap();
        limits.push(limit);
    }
    for limit in &limits {
        assert_eq!(store.get(&limit.target).await.unwrap(), Some(limit.clone()));
    }
    let empty = v2::Limit::new(targets[1].clone(), vec![], vec![]).unwrap();
    let request = limit_request(&empty.target, limit_account("https://external.example", 1));
    store
        .set(empty.clone(), &request, &LimitAuthorizer(true), &facts)
        .await
        .unwrap();
    assert_eq!(store.get(&empty.target).await.unwrap(), Some(empty.clone()));
    assert_eq!(
        store.get(&targets[2]).await.unwrap(),
        Some(limits[2].clone())
    );
    for target in &targets {
        let request = limit_request(target, limit_account("https://external.example", 1));
        assert!(
            store
                .remove(target, &request, &LimitAuthorizer(true), &facts)
                .await
                .unwrap()
        );
        assert!(
            !store
                .remove(target, &request, &LimitAuthorizer(true), &facts)
                .await
                .unwrap()
        );
        assert_eq!(store.get(target).await.unwrap(), None);
    }
}

pub async fn test_limit_changes_require_owner_scope(deps: &Deps) {
    let issuer = GolemIssuer::generate();
    let (_, store) = limit_store(deps, &issuer);
    let facts = LimitFacts::new(&issuer);
    let target = v2::LimitTarget::Account(AccountId(Uuid::from_u128(2)));
    let limit = v2::Limit::new(target.clone(), vec![], vec![]).unwrap();
    let request = limit_request(&target, limit_account(&issuer.to_string(), 1));
    for target in [
        target.clone(),
        v2::LimitTarget::AgentType {
            environment_id: EnvironmentId(Uuid::from_u128(10)),
            agent_type: AgentTypeName("Support".into()),
        },
        v2::LimitTarget::Tool {
            environment_id: EnvironmentId(Uuid::from_u128(10)),
            tool_name: "git".parse().unwrap(),
        },
    ] {
        let limit = v2::Limit::new(target.clone(), vec![], vec![]).unwrap();
        let request = limit_request(&target, request.principal.clone());
        store
            .set(limit.clone(), &request, &LimitAuthorizer(true), &facts)
            .await
            .unwrap();
        let replacement = v2::Limit::new(
            target.clone(),
            vec!["network(?account) @ * : connect : *:443".parse().unwrap()],
            vec![],
        )
        .unwrap();
        assert!(matches!(
            store
                .set(replacement, &request, &LimitAuthorizer(false), &facts)
                .await,
            Err(LimitServiceError::Denied(_))
        ));
        assert!(matches!(
            store
                .remove(&target, &request, &LimitAuthorizer(false), &facts)
                .await,
            Err(LimitServiceError::Denied(_))
        ));
        assert_eq!(store.get(&target).await.unwrap(), Some(limit));
        if !matches!(target, v2::LimitTarget::Account(_)) {
            store
                .remove(&target, &request, &LimitAuthorizer(true), &facts)
                .await
                .unwrap();
        }
    }
    let other = limit_request(
        &v2::LimitTarget::Account(AccountId(Uuid::from_u128(3))),
        request.principal.clone(),
    );
    assert!(matches!(
        store
            .set(limit.clone(), &other, &LimitAuthorizer(true), &facts)
            .await,
        Err(LimitServiceError::InvalidRequest)
    ));
    assert!(matches!(
        store
            .remove(&target, &other, &LimitAuthorizer(true), &facts)
            .await,
        Err(LimitServiceError::InvalidRequest)
    ));
    let mut wrong_operation = request.clone();
    wrong_operation.operation = Operation::single(
        CatalogOperation::UpdateAccount,
        Resource::None,
        Target::Account(AccountTarget {
            account_id: AccountId(Uuid::from_u128(2)),
        }),
    )
    .unwrap();
    assert!(matches!(
        store
            .set(
                limit.clone(),
                &wrong_operation,
                &LimitAuthorizer(true),
                &facts
            )
            .await,
        Err(LimitServiceError::InvalidRequest)
    ));
    assert_eq!(store.get(&target).await.unwrap(), Some(limit));
    store
        .remove(&target, &request, &LimitAuthorizer(true), &facts)
        .await
        .unwrap();
    let absent = v2::LimitTarget::Account(AccountId(Uuid::from_u128(4)));
    let request = limit_request(&absent, request.principal);
    assert!(matches!(
        store
            .remove(&absent, &request, &LimitAuthorizer(false), &facts)
            .await,
        Err(LimitServiceError::Denied(_))
    ));
}

pub async fn test_limit_changes_refuse_self_and_enclosing_targets(deps: &Deps) {
    let issuer = GolemIssuer::generate();
    let (_, store) = limit_store(deps, &issuer);
    let mut facts = LimitFacts::new(&issuer);
    let env = EnvironmentId(Uuid::from_u128(10));
    let agent = AgentPrincipal::of_agent(
        issuer.to_string(),
        golem_common::model::AgentId::from_parts(7, 1),
        golem_common::model::AgentFingerprint(Uuid::from_u128(99)),
        AgentTypeName("Support".into()),
        env,
    );
    let own_agent = v2::LimitTarget::Agent {
        agent_id: agent.address,
        fingerprint: agent.fingerprint,
    };
    facts.agents.push((
        agent.address,
        AgentPlace {
            environment: facts.environment(&env).unwrap(),
            agent_type: agent.agent_type.clone(),
        },
    ));
    let own_type = v2::LimitTarget::AgentType {
        environment_id: env,
        agent_type: agent.agent_type.clone(),
    };
    let own_tool = v2::LimitTarget::Tool {
        environment_id: env,
        tool_name: "git".parse().unwrap(),
    };
    let tool = Principal::Tool(ToolPrincipal {
        issuer: issuer.to_string(),
        environment_id: env,
        tool_name: "git".parse().unwrap(),
    });
    for (principal, targets) in [
        (
            limit_account(&issuer.to_string(), 2),
            vec![
                v2::LimitTarget::Account(AccountId(Uuid::from_u128(1))),
                v2::LimitTarget::Account(AccountId(Uuid::from_u128(2))),
            ],
        ),
        (
            Principal::Agent(agent.clone()),
            vec![
                v2::LimitTarget::Account(AccountId(Uuid::from_u128(1))),
                v2::LimitTarget::Account(AccountId(Uuid::from_u128(2))),
                own_type.clone(),
                own_agent,
                v2::LimitTarget::Agent {
                    agent_id: agent.address,
                    fingerprint: golem_common::model::AgentFingerprint(Uuid::from_u128(100)),
                },
            ],
        ),
        (
            tool.clone(),
            vec![
                v2::LimitTarget::Account(AccountId(Uuid::from_u128(1))),
                v2::LimitTarget::Account(AccountId(Uuid::from_u128(2))),
                own_tool.clone(),
            ],
        ),
    ] {
        for target in targets {
            let mut request = limit_request(&target, principal.clone());
            request.caller.original = limit_account("https://external.example", 99);
            assert!(matches!(
                store
                    .check_change(&target, &request, &LimitAuthorizer(true), &facts)
                    .await,
                Err(LimitServiceError::Denied(_))
            ));
            if !matches!(target, v2::LimitTarget::Agent { .. }) {
                assert!(matches!(
                    store
                        .set(
                            v2::Limit::new(target.clone(), vec![], vec![]).unwrap(),
                            &request,
                            &LimitAuthorizer(true),
                            &facts
                        )
                        .await,
                    Err(LimitServiceError::Denied(_))
                ));
                assert!(matches!(
                    store
                        .remove(&target, &request, &LimitAuthorizer(true), &facts)
                        .await,
                    Err(LimitServiceError::Denied(_))
                ));
                assert_eq!(store.get(&target).await.unwrap(), None);
            }
        }
    }
    for principal in [
        limit_account(&issuer.to_string(), 2),
        Principal::Agent(agent.clone()),
        tool.clone(),
    ] {
        for id in [3, 4] {
            let target = v2::LimitTarget::Account(AccountId(Uuid::from_u128(id)));
            let request = limit_request(&target, principal.clone());
            store
                .check_change(&target, &request, &LimitAuthorizer(true), &facts)
                .await
                .unwrap();
        }
    }
    let sibling = v2::LimitTarget::Account(AccountId(Uuid::from_u128(2)));
    store
        .check_change(
            &sibling,
            &limit_request(&sibling, limit_account(&issuer.to_string(), 4)),
            &LimitAuthorizer(true),
            &facts,
        )
        .await
        .unwrap();
    for (environment_id, name) in [
        (EnvironmentId(Uuid::from_u128(11)), "Support"),
        (env, "Other"),
    ] {
        let target = v2::LimitTarget::AgentType {
            environment_id,
            agent_type: AgentTypeName(name.into()),
        };
        store
            .check_change(
                &target,
                &limit_request(&target, Principal::Agent(agent.clone())),
                &LimitAuthorizer(true),
                &facts,
            )
            .await
            .unwrap();
    }
    for (environment_id, name) in [(EnvironmentId(Uuid::from_u128(11)), "git"), (env, "other")] {
        let target = v2::LimitTarget::Tool {
            environment_id,
            tool_name: name.parse().unwrap(),
        };
        store
            .check_change(
                &target,
                &limit_request(&target, tool.clone()),
                &LimitAuthorizer(true),
                &facts,
            )
            .await
            .unwrap();
    }
    let unknown = v2::LimitTarget::Account(AccountId(Uuid::from_u128(999)));
    let request = limit_request(&unknown, Principal::Agent(agent.clone()));
    assert!(matches!(
        store
            .check_change(&unknown, &request, &LimitAuthorizer(true), &facts)
            .await,
        Err(LimitServiceError::MissingFacts)
    ));
    let foreign = LimitFacts::new(&GolemIssuer::generate());
    let request = limit_request(&own_tool, limit_account(&issuer.to_string(), 1));
    assert!(matches!(
        store
            .check_change(&own_tool, &request, &LimitAuthorizer(true), &foreign)
            .await,
        Err(LimitServiceError::MissingFacts)
    ));
    facts.environments.clear();
    let target = v2::LimitTarget::Account(AccountId(Uuid::from_u128(1)));
    let request = limit_request(&target, Principal::Agent(agent.clone()));
    assert!(matches!(
        store
            .check_change(&target, &request, &LimitAuthorizer(true), &facts)
            .await,
        Err(LimitServiceError::MissingFacts)
    ));
    let external = Principal::Agent(AgentPrincipal {
        issuer: "https://external.example".into(),
        ..agent
    });
    let request = limit_request(&own_type, external);
    store
        .check_change(&own_type, &request, &LimitAuthorizer(true), &facts)
        .await
        .unwrap();
    let external = Principal::Tool(ToolPrincipal {
        issuer: "https://external.example".into(),
        environment_id: env,
        tool_name: "git".parse().unwrap(),
    });
    let request = limit_request(&own_tool, external);
    store
        .check_change(&own_tool, &request, &LimitAuthorizer(true), &facts)
        .await
        .unwrap();
    let own_account = v2::LimitTarget::Account(AccountId(Uuid::from_u128(2)));
    let request = limit_request(&own_account, limit_account("https://external.example", 2));
    store
        .check_change(&own_account, &request, &LimitAuthorizer(true), &facts)
        .await
        .unwrap();
}

pub async fn test_limit_survives_redeployment(deps: &Deps) {
    let env = setup_resolve_env(deps).await;
    let issuer = GolemIssuer::generate();
    let (_, store) = limit_store(deps, &issuer);
    let facts = LimitFacts::new(&issuer);
    let targets = [
        v2::LimitTarget::AgentType {
            environment_id: EnvironmentId(env.environment_id),
            agent_type: AgentTypeName("shared-name".into()),
        },
        v2::LimitTarget::Tool {
            environment_id: EnvironmentId(env.environment_id),
            tool_name: "shared-name".parse().unwrap(),
        },
    ];
    deps.full_deployment_repo
        .deploy_current(
            type_id_deployment(deps, &env, 2, "shared-name").await,
            false,
        )
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    for target in &targets {
        store
            .set(
                v2::Limit::new(target.clone(), vec![], vec![]).unwrap(),
                &limit_request(target, limit_account("https://external.example", 1)),
                &LimitAuthorizer(true),
                &facts,
            )
            .await
            .unwrap();
    }
    deps.full_deployment_repo
        .deploy_current(
            type_id_deployment(deps, &env, 3, "shared-name").await,
            false,
        )
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    let (_, fresh) = limit_store(deps, &issuer);
    for target in &targets {
        assert_eq!(
            fresh.get(target).await.unwrap(),
            Some(v2::Limit::new(target.clone(), vec![], vec![]).unwrap())
        );
        let replacement = v2::Limit::new(
            target.clone(),
            vec!["network(?account) @ * : connect : *:443".parse().unwrap()],
            vec![],
        )
        .unwrap();
        fresh
            .set(
                replacement.clone(),
                &limit_request(target, limit_account("https://external.example", 1)),
                &LimitAuthorizer(true),
                &facts,
            )
            .await
            .unwrap();
        assert_eq!(store.get(target).await.unwrap(), Some(replacement));
    }
}

pub async fn test_limit_store_refuses_agent_rows(deps: &Deps) {
    let issuer = GolemIssuer::generate();
    let (repo, store) = limit_store(deps, &issuer);
    let before = limit_row_count(deps).await;
    let mut facts = LimitFacts::new(&issuer);
    let id = golem_common::model::AgentId::from_parts(7, 1);
    facts.agents.push((
        id,
        AgentPlace {
            environment: facts
                .environment(&EnvironmentId(Uuid::from_u128(10)))
                .unwrap(),
            agent_type: AgentTypeName("Support".into()),
        },
    ));
    let target = v2::LimitTarget::Agent {
        agent_id: id,
        fingerprint: golem_common::model::AgentFingerprint(Uuid::from_u128(99)),
    };
    let limit = v2::Limit::new(target.clone(), vec![], vec![]).unwrap();
    let request = limit_request(&target, limit_account("https://external.example", 1));
    store
        .check_change(&target, &request, &LimitAuthorizer(true), &facts)
        .await
        .unwrap();
    let mut wrong = request.clone();
    let other = v2::LimitTarget::Agent {
        agent_id: id,
        fingerprint: golem_common::model::AgentFingerprint(Uuid::from_u128(100)),
    };
    wrong.operation = limit_request(&other, request.principal.clone()).operation;
    assert!(matches!(
        store
            .check_change(&target, &wrong, &LimitAuthorizer(true), &facts)
            .await,
        Err(LimitServiceError::InvalidRequest)
    ));
    facts.environments.push((
        EnvironmentId(Uuid::from_u128(11)),
        EnvironmentPlace {
            account: "/acme/a".parse().unwrap(),
            application: ApplicationName("shop".into()),
            environment: EnvironmentName("staging".into()),
        },
    ));
    let Target::Agent(place) = request.operation.parts()[0].target.clone() else {
        unreachable!();
    };
    for wrong_place in [
        AgentTarget {
            agent_type: AgentTypeName("Other".into()),
            ..place.clone()
        },
        AgentTarget {
            environment_id: EnvironmentId(Uuid::from_u128(11)),
            ..place
        },
    ] {
        let mut wrong = request.clone();
        wrong.operation = Operation::single(
            CatalogOperation::LimitAgent,
            Resource::None,
            Target::Agent(wrong_place),
        )
        .unwrap();
        assert!(matches!(
            store
                .check_change(&target, &wrong, &LimitAuthorizer(true), &facts)
                .await,
            Err(LimitServiceError::InvalidRequest)
        ));
    }
    let unknown = v2::LimitTarget::Agent {
        agent_id: golem_common::model::AgentId::from_parts(7, 2),
        fingerprint: golem_common::model::AgentFingerprint(Uuid::from_u128(99)),
    };
    assert!(matches!(
        store
            .check_change(
                &unknown,
                &limit_request(&unknown, request.principal.clone()),
                &LimitAuthorizer(true),
                &facts
            )
            .await,
        Err(LimitServiceError::MissingFacts)
    ));
    assert!(matches!(
        repo.get(&target).await,
        Err(LimitRepoError::AgentLimit)
    ));
    assert!(matches!(
        repo.set(&limit).await,
        Err(LimitRepoError::AgentLimit)
    ));
    assert!(matches!(
        repo.remove(&target).await,
        Err(LimitRepoError::AgentLimit)
    ));
    assert!(matches!(
        store.get(&target).await,
        Err(LimitServiceError::AgentLimit)
    ));
    assert!(matches!(
        store
            .set(limit, &request, &LimitAuthorizer(true), &facts)
            .await,
        Err(LimitServiceError::AgentLimit)
    ));
    assert!(matches!(
        store
            .remove(&target, &request, &LimitAuthorizer(true), &facts)
            .await,
        Err(LimitServiceError::AgentLimit)
    ));
    assert_eq!(limit_row_count(deps).await, before);
}

pub async fn test_limit_store_accepts_the_longest_deployable_names(deps: &Deps) {
    let issuer = GolemIssuer::generate();
    let (_, store) = limit_store(deps, &issuer);
    let facts = LimitFacts::new(&issuer);
    // Pseudo-random letters, so that PostgreSQL cannot compress the index row.
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut name = |len: usize| -> String {
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                char::from(b'a' + (state % 26) as u8)
            })
            .collect()
    };
    let environment_id = EnvironmentId(Uuid::from_u128(10));
    // The longest names that the `environment_agent_type_ids` key accepts on PostgreSQL.
    for target in [
        v2::LimitTarget::AgentType {
            environment_id,
            agent_type: AgentTypeName(name(2664)),
        },
        v2::LimitTarget::Tool {
            environment_id,
            tool_name: name(2668).parse().unwrap(),
        },
    ] {
        let limit = v2::Limit::new(target.clone(), vec![], vec![]).unwrap();
        let request = limit_request(&target, limit_account("https://external.example", 1));
        store
            .set(limit.clone(), &request, &LimitAuthorizer(true), &facts)
            .await
            .unwrap();
        assert_eq!(store.get(&target).await.unwrap(), Some(limit));
        assert!(
            store
                .remove(&target, &request, &LimitAuthorizer(true), &facts)
                .await
                .unwrap()
        );
    }
}

async fn limit_row_count(deps: &Deps) -> i64 {
    let count: (i64,) = match &deps.test_db {
        TestDb::Postgres(pool) => pool
            .with_ro("test", "limit_rows")
            .fetch_one_as(sqlx::query_as("SELECT COUNT(*) FROM limits"))
            .await
            .unwrap(),
        TestDb::Sqlite(pool) => pool
            .with_ro("test", "limit_rows")
            .fetch_one_as(sqlx::query_as("SELECT COUNT(*) FROM limits"))
            .await
            .unwrap(),
    };
    count.0
}

fn stored_card_v2(ancestors: Vec<v2::CardId>) -> v2::Card {
    v2::Card {
        id: v2::CardId::Stored(Uuid::new_v4()),
        ancestors,
        grants: vec!["kv(?env) @ * : read : *".parse().unwrap()],
        except: Vec::new(),
        conditions: Vec::new(),
        bounds: Vec::new(),
        token_permission: false,
        confinement: None,
        revoked_at: None,
    }
}

fn derived_card_v2(parents: &[&v2::Card]) -> v2::Card {
    let mut ancestors: Vec<v2::CardId> = Vec::new();
    for parent in parents {
        for id in parent.ancestors.iter().chain([&parent.id]) {
            if !ancestors.contains(id) {
                ancestors.push(id.clone());
            }
        }
    }
    stored_card_v2(ancestors)
}

fn person_pair() -> Pair {
    Pair::new("https://login.acme.example", Uuid::new_v4().to_string())
}

fn tool_pair(issuer: &GolemIssuer) -> Pair {
    Pair::new(
        issuer.as_str(),
        GolemSubject::Tool {
            environment_id: EnvironmentId(Uuid::new_v4()),
            tool_name: ToolName::try_from("pdf").unwrap(),
        }
        .to_string(),
    )
}

fn agent_v2() -> (AgentId, AgentFingerprint) {
    (
        AgentId::from_parts(7, Uuid::new_v4().as_u128() >> 38),
        AgentFingerprint::new(),
    )
}

fn card_ids_v2(cards: Vec<v2::Card>) -> Vec<v2::CardId> {
    cards.into_iter().map(|card| card.id).collect()
}

async fn card_store_row_counts(deps: &Deps) -> (i64, i64, i64, i64) {
    let query = "SELECT (SELECT COUNT(*) FROM stored_cards), (SELECT COUNT(*) FROM wallet_entries), (SELECT COUNT(*) FROM initial_card_revocations), (SELECT COUNT(*) FROM narrowing_revocations)";
    match &deps.test_db {
        TestDb::Postgres(pool) => pool
            .with_ro("test", "card_store_row_counts")
            .fetch_one_as(sqlx::query_as(query))
            .await
            .unwrap(),
        TestDb::Sqlite(pool) => pool
            .with_ro("test", "card_store_row_counts")
            .fetch_one_as(sqlx::query_as(query))
            .await
            .unwrap(),
    }
}

pub async fn test_card_store_reads_only_by_holder_or_card_id(deps: &Deps) {
    let (store, _) = card_store_v2(deps);
    let alice = person_pair();
    let bob = person_pair();
    let alice_card = stored_card_v2(Vec::new());
    let bob_card = stored_card_v2(Vec::new());
    store.store(alice_card.clone()).await.unwrap();
    store.store(bob_card.clone()).await.unwrap();
    store.install(&alice, &alice_card.id).await.unwrap();
    store.install(&bob, &bob_card.id).await.unwrap();

    assert_eq!(
        card_ids_v2(store.wallet(&alice).await.unwrap()),
        vec![alice_card.id.clone()]
    );
    assert_eq!(
        card_ids_v2(store.wallet(&bob).await.unwrap()),
        vec![bob_card.id.clone()]
    );
    assert_eq!(store.wallet(&person_pair()).await.unwrap(), Vec::new());
    assert_eq!(store.get(&bob_card.id).await.unwrap(), Some(bob_card));

    let tables = "('stored_cards', 'wallet_entries', 'initial_card_revocations', 'narrowing_revocations', 'invocation_creation_revocations')";
    let indexes: Vec<(String, bool)> = match &deps.test_db {
        TestDb::Postgres(pool) => pool
            .with_ro("test", "card_store_indexes")
            .fetch_all_as(sqlx::query_as(&format!(
                "SELECT i.relname::TEXT, x.indisprimary FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid JOIN pg_class t ON t.oid = x.indrelid WHERE t.relname IN {tables}"
            )))
            .await
            .unwrap(),
        TestDb::Sqlite(pool) => pool
            .with_ro("test", "card_store_indexes")
            .fetch_all_as(sqlx::query_as(&format!(
                "SELECT l.name, l.origin = 'pk' FROM sqlite_master m JOIN pragma_index_list(m.name) l WHERE m.type = 'table' AND m.name IN {tables}"
            )))
            .await
            .unwrap(),
    };
    assert!(indexes.len() >= 5, "{indexes:?}");
    for (name, primary) in indexes {
        assert!(primary, "index {name} serves a read that is not by its key");
    }
}

pub async fn test_card_store_keeps_one_record_for_two_installations(deps: &Deps) {
    let (store, issuer) = card_store_v2(deps);
    let bob = person_pair();
    let pdf = tool_pair(&issuer);
    let card = stored_card_v2(Vec::new());
    let before = card_store_row_counts(deps).await;
    store.store(card.clone()).await.unwrap();
    store.install(&bob, &card.id).await.unwrap();
    store.install(&pdf, &card.id).await.unwrap();
    store.install(&pdf, &card.id).await.unwrap();
    let after = card_store_row_counts(deps).await;
    assert_eq!((after.0 - before.0, after.1 - before.1), (1, 2));

    assert!(store.uninstall(&bob, &card.id).await.unwrap());
    assert_eq!(store.wallet(&bob).await.unwrap(), Vec::new());
    assert_eq!(store.wallet(&pdf).await.unwrap(), vec![card.clone()]);
    assert_eq!(store.get(&card.id).await.unwrap(), Some(card.clone()));

    store.install(&bob, &card.id).await.unwrap();
    assert!(store.revoke(&card.id).await.unwrap());
    for holder in [&bob, &pdf] {
        let held = store.wallet(holder).await.unwrap();
        assert_eq!(card_ids_v2(held.clone()), vec![card.id.clone()]);
        assert!(store.is_revoked(&held[0]).await.unwrap());
    }

    assert!(store.uninstall(&bob, &card.id).await.unwrap());
    assert!(!store.uninstall(&bob, &card.id).await.unwrap());
    let record = store.get(&card.id).await.unwrap().unwrap();
    assert!(record.revoked_at.is_some());
    assert!(!store.revoke(&card.id).await.unwrap());
}

pub async fn test_card_store_tombstone_ends_descendants_through_ancestor_lists(deps: &Deps) {
    let (store, _) = card_store_v2(deps);
    let root = stored_card_v2(Vec::new());
    let left = derived_card_v2(&[&root]);
    let right = derived_card_v2(&[&root]);
    let diamond = derived_card_v2(&[&left, &right]);
    assert_eq!(
        diamond.ancestors,
        vec![root.id.clone(), left.id.clone(), right.id.clone()]
    );
    for card in [&root, &left, &right, &diamond] {
        store.store(card.clone()).await.unwrap();
    }

    assert!(store.revoke(&left.id).await.unwrap());

    let mut tombstones = Vec::new();
    for card in [&root, &left, &right, &diamond] {
        let stored = store.get(&card.id).await.unwrap().unwrap();
        if stored.revoked_at.is_some() {
            tombstones.push(stored.id.clone());
        }
        assert_eq!(
            store.is_revoked(&stored).await.unwrap(),
            card.id == left.id || card.id == diamond.id,
            "{}",
            card.id
        );
    }
    assert_eq!(tombstones, vec![left.id.clone()]);
}

pub async fn test_card_store_keeps_the_full_ancestor_list(deps: &Deps) {
    let (store, issuer) = card_store_v2(deps);
    let (agent_id, fingerprint) = agent_v2();
    let initial = v2::CardId::Initial {
        holder: tool_pair(&issuer),
        declared_by: v2::TypeOrTool::Tool {
            environment_id: EnvironmentId(Uuid::new_v4()),
            tool_name: ToolName::try_from("pdf").unwrap(),
        },
    };
    let narrowing = v2::CardId::Narrowing {
        agent_id,
        fingerprint,
        entry: OplogIndex::from_u64(5),
    };
    let first = stored_card_v2(vec![initial.clone()]);
    let second = derived_card_v2(&[&first]);
    let mut card = derived_card_v2(&[&second]);
    card.ancestors.insert(1, narrowing.clone());
    store.store(first.clone()).await.unwrap();
    store.store(second.clone()).await.unwrap();
    store.store(card.clone()).await.unwrap();

    let stored = store.get(&card.id).await.unwrap().unwrap();
    assert_eq!(stored, card);
    assert_eq!(
        stored.ancestors,
        vec![
            initial.clone(),
            narrowing,
            first.id.clone(),
            second.id.clone()
        ]
    );
    assert!(!store.is_revoked(&stored).await.unwrap());

    assert!(store.revoke(&initial).await.unwrap());
    assert!(!store.revoke(&initial).await.unwrap());
    assert!(store.is_revoked(&stored).await.unwrap());

    let lent = v2::CardId::Lent {
        invocation: v2::InvocationRef::Agent {
            agent_id,
            fingerprint,
            invocation_id: InvocationId(Uuid::new_v4()),
        },
        ordinal: 0,
    };
    assert!(matches!(
        store.revoke(&lent).await,
        Err(CardStoreError::Store(CardStoreRepoError::NoTombstoneHere(
            _
        )))
    ));
    assert!(!store.is_revoked(&stored_card_v2(vec![lent])).await.unwrap());

    assert!(matches!(
        store
            .store(v2::Card {
                id: initial.clone(),
                ..stored_card_v2(Vec::new())
            })
            .await,
        Err(CardStoreError::Store(CardStoreRepoError::NotStored(_)))
    ));
    assert!(matches!(
        store.install(&person_pair(), &initial).await,
        Err(CardStoreError::Store(CardStoreRepoError::NotStored(_)))
    ));
    assert!(matches!(
        store.store(card.clone()).await,
        Err(CardStoreError::Store(
            CardStoreRepoError::CardAlreadyExists(_)
        ))
    ));
    assert!(matches!(
        store
            .install(&person_pair(), &v2::CardId::Stored(Uuid::new_v4()))
            .await,
        Err(CardStoreError::Store(CardStoreRepoError::UnknownCard(_)))
    ));
}

pub async fn test_card_store_keeps_invocation_creation_tombstones(deps: &Deps) {
    let (store, _) = card_store_v2(deps);
    let (agent_id, fingerprint) = agent_v2();
    let environment_id = EnvironmentId(Uuid::new_v4());
    let hosted_tool = |start: u64| {
        v2::InvocationRef::Entity(
            EntityInvocationRef::new(
                environment_id,
                agent_id,
                fingerprint,
                AgentEntity::Tool(ToolName::try_from("search").unwrap()),
                OplogIndex::from_u64(start),
            )
            .unwrap(),
        )
    };
    let creation = |entity: v2::EntityRef, issuance: u32| v2::CardId::Creation { entity, issuance };
    let acceptance = creation(v2::EntityRef::Invocation(hosted_tool(41)), 0);
    let same_owner = creation(v2::EntityRef::Invocation(hosted_tool(59)), 0);
    let next_issuance = creation(v2::EntityRef::Invocation(hosted_tool(41)), 1);
    let standalone = creation(
        v2::EntityRef::Invocation(v2::InvocationRef::Tool {
            environment_id,
            tool_name: ToolName::try_from("search").unwrap(),
            invocation_id: InvocationId(Uuid::new_v4()),
        }),
        0,
    );
    let agent_invocation = creation(
        v2::EntityRef::Invocation(v2::InvocationRef::Agent {
            agent_id,
            fingerprint,
            invocation_id: InvocationId(Uuid::new_v4()),
        }),
        0,
    );

    assert!(store.revoke(&acceptance).await.unwrap());
    assert!(!store.revoke(&acceptance).await.unwrap());
    assert!(store.revoke(&standalone).await.unwrap());
    assert!(store.revoke(&agent_invocation).await.unwrap());

    let query = "SELECT COUNT(*) FROM invocation_creation_revocations WHERE card_id = $1";
    for card_id in [&acceptance, &standalone, &agent_invocation] {
        let (rows,): (i64,) = match &deps.test_db {
            TestDb::Postgres(pool) => pool
                .with_ro("test", "invocation_creation_revocations")
                .fetch_one_as(sqlx::query_as(query).bind(card_id.to_string()))
                .await
                .unwrap(),
            TestDb::Sqlite(pool) => pool
                .with_ro("test", "invocation_creation_revocations")
                .fetch_one_as(sqlx::query_as(query).bind(card_id.to_string()))
                .await
                .unwrap(),
        };
        assert_eq!(rows, 1, "{card_id}");
    }

    for (ancestor, revoked) in [
        (&acceptance, true),
        (&standalone, true),
        (&agent_invocation, true),
        (&same_owner, false),
        (&next_issuance, false),
    ] {
        let card = stored_card_v2(vec![ancestor.clone()]);
        store.store(card.clone()).await.unwrap();
        let stored = store.get(&card.id).await.unwrap().unwrap();
        assert_eq!(
            store.is_revoked(&stored).await.unwrap(),
            revoked,
            "{ancestor}"
        );
    }

    for entity in [
        v2::EntityRef::Promise(EntityIdText("promise-7".to_string())),
        v2::EntityRef::Agent {
            agent_id,
            fingerprint,
        },
    ] {
        let card_id = creation(entity, 0);
        assert!(matches!(
            store.revoke(&card_id).await,
            Err(CardStoreError::Store(CardStoreRepoError::NoTombstoneHere(
                _
            )))
        ));
        assert!(
            !store
                .is_revoked(&stored_card_v2(vec![card_id]))
                .await
                .unwrap()
        );
    }
}

pub async fn test_card_store_revokes_through_a_chain_of_a_thousand_derivations(deps: &Deps) {
    let (store, _) = card_store_v2(deps);
    let mut chain = vec![stored_card_v2(Vec::new())];
    for _ in 1..1000 {
        let next = derived_card_v2(&[chain.last().unwrap()]);
        chain.push(next);
    }
    for card in &chain {
        store.store(card.clone()).await.unwrap();
    }
    let last = store.get(&chain[999].id).await.unwrap().unwrap();
    assert_eq!(last.ancestors.len(), 999);
    let before_middle = store.get(&chain[699].id).await.unwrap().unwrap();
    assert!(!store.is_revoked(&last).await.unwrap());

    assert!(store.revoke(&chain[700].id).await.unwrap());
    assert!(store.is_revoked(&last).await.unwrap());
    assert!(!store.is_revoked(&before_middle).await.unwrap());

    assert!(store.revoke(&chain[0].id).await.unwrap());
    assert!(store.is_revoked(&before_middle).await.unwrap());
}

pub async fn test_card_store_writes_no_row_per_agent(deps: &Deps) {
    let (store, issuer) = card_store_v2(deps);
    let (agent_id, fingerprint) = agent_v2();
    let agent = Pair::new(
        issuer.as_str(),
        GolemSubject::Agent {
            agent_id: agent_id.0,
            fingerprint,
        }
        .to_string(),
    );
    let card = stored_card_v2(Vec::new());
    store.store(card.clone()).await.unwrap();
    let before = card_store_row_counts(deps).await;

    assert!(matches!(
        store.install(&agent, &card.id).await,
        Err(CardStoreError::AgentWallet(_))
    ));
    assert!(matches!(
        store.uninstall(&agent, &card.id).await,
        Err(CardStoreError::AgentWallet(_))
    ));
    assert!(matches!(
        store.wallet(&agent).await,
        Err(CardStoreError::AgentWallet(_))
    ));
    assert_eq!(card_store_row_counts(deps).await, before);

    let narrowing = v2::CardId::Narrowing {
        agent_id,
        fingerprint,
        entry: OplogIndex::from_u64(3),
    };
    let derived = stored_card_v2(vec![narrowing.clone()]);
    assert!(!store.is_revoked(&derived).await.unwrap());
    assert!(store.revoke(&narrowing).await.unwrap());
    assert!(!store.revoke(&narrowing).await.unwrap());
    let after = card_store_row_counts(deps).await;
    assert_eq!(after, (before.0, before.1, before.2, before.3 + 1));
    assert!(store.is_revoked(&derived).await.unwrap());
}

pub async fn test_card_store_accepts_holders_and_initial_cards_of_any_size(deps: &Deps) {
    let (store, _) = card_store_v2(deps);
    // Random text, so that no backend can compress it below its index entry limit.
    let long = |prefix: &str| {
        let mut text = prefix.to_string();
        for _ in 0..250 {
            text.push_str(&Uuid::new_v4().to_string());
        }
        text
    };
    let holder = Pair::new(long("https://login."), long(""));
    let neighbour = Pair::new(holder.issuer.clone(), format!("{}-", holder.subject));
    let card = stored_card_v2(Vec::new());
    store.store(card.clone()).await.unwrap();

    store.install(&holder, &card.id).await.unwrap();
    assert_eq!(store.wallet(&holder).await.unwrap(), vec![card.clone()]);
    assert_eq!(store.wallet(&neighbour).await.unwrap(), Vec::new());
    assert!(!store.uninstall(&neighbour, &card.id).await.unwrap());
    assert!(store.uninstall(&holder, &card.id).await.unwrap());

    let initial = v2::CardId::Initial {
        holder: holder.clone(),
        declared_by: v2::TypeOrTool::Tool {
            environment_id: EnvironmentId(Uuid::new_v4()),
            tool_name: ToolName::try_from("pdf").unwrap(),
        },
    };
    let other_initial = v2::CardId::Initial {
        holder: neighbour,
        declared_by: v2::TypeOrTool::Tool {
            environment_id: EnvironmentId(Uuid::new_v4()),
            tool_name: ToolName::try_from("pdf").unwrap(),
        },
    };
    let derived = stored_card_v2(vec![initial.clone()]);
    assert!(store.revoke(&initial).await.unwrap());
    assert!(!store.revoke(&initial).await.unwrap());
    assert!(store.is_revoked(&derived).await.unwrap());
    assert!(
        !store
            .is_revoked(&stored_card_v2(vec![other_initial]))
            .await
            .unwrap()
    );
}

pub async fn test_card_store_revoke_racing_store_leaves_a_tombstone(deps: &Deps) {
    let (store, _) = card_store_v2(deps);
    for _ in 0..200 {
        let card = stored_card_v2(Vec::new());
        // Polling the revoke first sends its update before the insert, which opens the window
        // where the update finds no record and the follow-up read finds a live one.
        let (revoked, stored) = tokio::join!(store.revoke(&card.id), store.store(card.clone()));
        stored.unwrap();
        match revoked {
            Ok(_) => {
                let record = store.get(&card.id).await.unwrap().unwrap();
                assert!(
                    record.revoked_at.is_some(),
                    "revoke of {} returned Ok but left the card live",
                    card.id
                );
            }
            Err(CardStoreError::Store(CardStoreRepoError::UnknownCard(_))) => {}
            Err(other) => panic!("unexpected revoke error: {other}"),
        }
    }
}

pub async fn test_card_store_install_racing_store_leaves_a_wallet_entry(deps: &Deps) {
    let (store, _) = card_store_v2(deps);
    for _ in 0..200 {
        let holder = person_pair();
        let card = stored_card_v2(Vec::new());
        // Polling the install first sends its statements before the insert of the record, which
        // opens the window where install looks for the card before the record commits.
        let (installed, stored) =
            tokio::join!(store.install(&holder, &card.id), store.store(card.clone()));
        stored.unwrap();
        match installed {
            Ok(()) => assert_eq!(
                store.wallet(&holder).await.unwrap(),
                vec![card.clone()],
                "install of {} returned Ok but left no wallet entry",
                card.id
            ),
            Err(CardStoreError::Store(CardStoreRepoError::UnknownCard(_))) => {}
            Err(other) => panic!("unexpected install error: {other}"),
        }
    }
}

pub async fn test_component_deletion_racing_runtime_derivation(deps: &Deps) {
    let TestDb::Postgres(pool) = &deps.test_db else {
        panic!("this race depends on PostgreSQL row-lock and statement-snapshot semantics");
    };
    let pool = pool.clone();
    let services = environment_service_deps(deps);
    let card_service = Arc::new(services.card_service);
    let component_repo = Arc::new(DbComponentRepo::new(pool.clone()));

    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let component_id = ComponentId(new_repo_uuid());
    let agent_type = AgentTypeName("agent".to_string());
    let initial_card = PolymorphicCard {
        card_id: CardId(new_repo_uuid()),
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: Timestamp::now(),
        expires_at: None,
        system_card: false,
    };
    let initial_card_id = initial_card.card_id;
    let metadata = ComponentMetadata::from_parts(
        KnownExports::default(),
        vec![],
        vec![],
        BTreeMap::from([(
            agent_type.clone(),
            AgentTypeProvisionConfig {
                initial_permissions: initial_card.clone(),
                env: BTreeMap::new(),
                config: Default::default(),
                plugins: Vec::new(),
                files: Vec::new(),
            },
        )]),
    );
    component_repo
        .create(
            env.revision.environment_id,
            "component-delete-runtime-race",
            ComponentRevisionRecord {
                component_id: component_id.0,
                revision_id: ComponentRevision::INITIAL.into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
                size: 0.into(),
                metadata: Blob::new(metadata),
                object_store_key: "component-delete-runtime-race".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            vec![CardRecord::polymorphic_creation(
                initial_card.clone(),
                Some(CardManagedBy::AgentInitial(CardManagedByAgentInitial {
                    component_id,
                    component_revision: ComponentRevision::INITIAL,
                    agent_type,
                })),
            )],
        )
        .await
        .unwrap();

    let mut second_parent_id = CardId::new();
    while second_parent_id <= initial_card_id {
        second_parent_id = CardId::new();
    }
    let mut provenance = runtime_card_provenance();
    provenance.environment_id = EnvironmentId(env.revision.environment_id);
    card_service
        .create_runtime_card(
            runtime_card(second_parent_id, Vec::new()),
            provenance.clone(),
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let mut blocker = pool
        .with_rw("test", "block_second_runtime_parent")
        .begin()
        .await
        .unwrap();
    blocker
        .execute(
            sqlx::query("SELECT card_id FROM cards WHERE card_id = $1 FOR UPDATE")
                .bind(second_parent_id.0),
        )
        .await
        .unwrap();

    let child_id = CardId::new();
    let create_task = tokio::spawn({
        let card_service = card_service.clone();
        async move {
            card_service
                .create_runtime_card(
                    runtime_card(child_id, vec![initial_card_id, second_parent_id]),
                    provenance,
                    &AuthCtx::System,
                )
                .await
        }
    });

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let delete_task = tokio::spawn({
        let component_repo = component_repo.clone();
        async move {
            component_repo
                .delete(owner.revision.account_id, component_id.0, 1)
                .await
        }
    });

    let mut deletion_is_blocked = false;
    for _ in 0..100 {
        let mut api = pool.with_ro("test", "observe_blocked_component_delete");
        if api
            .fetch_optional(sqlx::query(
                "SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE '%SELECT card_id, data, created_at, expires_at, system_card, managed_by%' AND query LIKE '%FOR UPDATE%'",
            ))
            .await
            .unwrap()
            .is_some()
        {
            deletion_is_blocked = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        deletion_is_blocked,
        "failed to block component deletion on the AgentInitial root held by runtime derivation"
    );

    blocker.commit().await.unwrap();
    create_task.await.unwrap().unwrap();
    match delete_task.await.unwrap() {
        Ok(_) => assert!(
            card_service
                .existing(vec![initial_card_id, child_id])
                .await
                .unwrap()
                .is_empty(),
            "a successful deletion must remove the AgentInitial root and concurrently committed runtime descendant"
        ),
        Err(ComponentRepoError::ConcurrentModification) => {}
        Err(error) => panic!(
            "a create/delete race must either complete atomically or use the component concurrency error category, but returned {error:?}"
        ),
    }
}

pub async fn test_component_deletion_racing_multi_parent_runtime_derivation(deps: &Deps) {
    let TestDb::Postgres(pool) = &deps.test_db else {
        panic!("this race depends on PostgreSQL row-lock semantics");
    };
    let pool = pool.clone();
    let services = environment_service_deps(deps);
    let card_service = Arc::new(services.card_service);
    let component_repo = Arc::new(DbComponentRepo::new(pool.clone()));

    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let component_id = ComponentId(new_repo_uuid());
    let low_card_id = CardId(Uuid::from_u128(1));
    let high_card_id = CardId(Uuid::from_u128(u128::MAX));
    let high_agent_type = AgentTypeName("a-high-card".to_string());
    let low_agent_type = AgentTypeName("b-low-card".to_string());
    let initial_card = |card_id| PolymorphicCard {
        card_id,
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: Timestamp::now(),
        expires_at: None,
        system_card: false,
    };
    let high_card = initial_card(high_card_id);
    let low_card = initial_card(low_card_id);
    let provision_config = |card: PolymorphicCard| AgentTypeProvisionConfig {
        initial_permissions: card,
        env: BTreeMap::new(),
        config: Default::default(),
        plugins: Vec::new(),
        files: Vec::new(),
    };
    let metadata = ComponentMetadata::from_parts(
        KnownExports::default(),
        vec![],
        vec![],
        BTreeMap::from([
            (high_agent_type.clone(), provision_config(high_card.clone())),
            (low_agent_type.clone(), provision_config(low_card.clone())),
        ]),
    );
    let card_record = |card: &PolymorphicCard, agent_type| {
        CardRecord::polymorphic_creation(
            card.clone(),
            Some(CardManagedBy::AgentInitial(CardManagedByAgentInitial {
                component_id,
                component_revision: ComponentRevision::INITIAL,
                agent_type,
            })),
        )
    };
    component_repo
        .create(
            env.revision.environment_id,
            "component-delete-multi-parent-runtime-race",
            ComponentRevisionRecord {
                component_id: component_id.0,
                revision_id: ComponentRevision::INITIAL.into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
                size: 0.into(),
                metadata: Blob::new(metadata),
                object_store_key: "component-delete-multi-parent-runtime-race".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            vec![
                card_record(&high_card, high_agent_type),
                card_record(&low_card, low_agent_type),
            ],
        )
        .await
        .unwrap();

    let mut blocker = pool
        .with_rw("test", "block_high_runtime_parent")
        .begin()
        .await
        .unwrap();
    blocker
        .execute(
            sqlx::query("SELECT card_id FROM cards WHERE card_id = $1 FOR UPDATE")
                .bind(high_card_id.0),
        )
        .await
        .unwrap();

    let delete_task = tokio::spawn({
        let component_repo = component_repo.clone();
        async move {
            component_repo
                .delete(owner.revision.account_id, component_id.0, 1)
                .await
        }
    });
    let mut deletion_is_blocked = false;
    for _ in 0..100 {
        let mut api = pool.with_ro("test", "observe_multi_parent_component_delete");
        if api
            .fetch_optional(sqlx::query(
                "SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE '%FROM cards%' AND query LIKE '%FOR UPDATE%'",
            ))
            .await
            .unwrap()
            .is_some()
        {
            deletion_is_blocked = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        deletion_is_blocked,
        "failed to block deletion on its first AgentInitial root"
    );

    let child_id = CardId::new();
    let mut provenance = runtime_card_provenance();
    provenance.environment_id = EnvironmentId(env.revision.environment_id);
    let create_task = tokio::spawn({
        let card_service = card_service.clone();
        async move {
            card_service
                .create_runtime_card(
                    runtime_card(child_id, vec![high_card_id, low_card_id]),
                    provenance,
                    &AuthCtx::System,
                )
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    blocker.commit().await.unwrap();

    let create_result = tokio::time::timeout(std::time::Duration::from_secs(5), create_task)
        .await
        .expect("runtime creation did not finish after PostgreSQL deadlock detection")
        .unwrap();
    let delete_result = tokio::time::timeout(std::time::Duration::from_secs(5), delete_task)
        .await
        .expect("component deletion did not finish after PostgreSQL deadlock detection")
        .unwrap();

    if let Err(error) = &create_result {
        assert!(
            !matches!(error, CardError::InternalError(_)),
            "runtime derivation versus component deletion must never surface an internal error, but returned {error:?}"
        );
    }
    match delete_result {
        Ok(_) => {
            assert!(
                card_service
                    .existing(vec![low_card_id, high_card_id, child_id])
                    .await
                    .unwrap()
                    .is_empty(),
                "a successful deletion must remove both roots and their runtime descendant"
            );
        }
        Err(ComponentRepoError::ConcurrentModification) => {}
        Err(error) => panic!(
            "runtime derivation versus component deletion must use the component concurrency category, but returned {error:?}"
        ),
    }
}

pub async fn test_component_deletion_racing_runtime_derivation_from_descendant(deps: &Deps) {
    let TestDb::Postgres(pool) = &deps.test_db else {
        panic!("this race depends on PostgreSQL row-lock semantics");
    };
    let pool = pool.clone();
    let services = environment_service_deps(deps);
    let card_service = Arc::new(services.card_service);
    let component_repo = Arc::new(DbComponentRepo::new(pool.clone()));

    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let component_id = ComponentId(new_repo_uuid());
    let root_id = CardId(Uuid::from_u128(u128::MAX));
    let descendant_id = CardId(Uuid::from_u128(2));
    let agent_type = AgentTypeName("agent".to_string());
    let initial_card = PolymorphicCard {
        card_id: root_id,
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: Timestamp::now(),
        expires_at: None,
        system_card: false,
    };
    let metadata = ComponentMetadata::from_parts(
        KnownExports::default(),
        vec![],
        vec![],
        BTreeMap::from([(
            agent_type.clone(),
            AgentTypeProvisionConfig {
                initial_permissions: initial_card.clone(),
                env: BTreeMap::new(),
                config: Default::default(),
                plugins: Vec::new(),
                files: Vec::new(),
            },
        )]),
    );
    component_repo
        .create(
            env.revision.environment_id,
            "component-delete-descendant-parent-race",
            ComponentRevisionRecord {
                component_id: component_id.0,
                revision_id: ComponentRevision::INITIAL.into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
                size: 0.into(),
                metadata: Blob::new(metadata),
                object_store_key: "component-delete-descendant-parent-race".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            vec![CardRecord::polymorphic_creation(
                initial_card,
                Some(CardManagedBy::AgentInitial(CardManagedByAgentInitial {
                    component_id,
                    component_revision: ComponentRevision::INITIAL,
                    agent_type,
                })),
            )],
        )
        .await
        .unwrap();

    let mut provenance = runtime_card_provenance();
    provenance.environment_id = EnvironmentId(env.revision.environment_id);
    card_service
        .create_runtime_card(
            runtime_card(descendant_id, vec![root_id]),
            provenance.clone(),
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let mut blocker = pool
        .with_rw("test", "block_runtime_descendant_parent")
        .begin()
        .await
        .unwrap();
    blocker
        .execute(
            sqlx::query("SELECT card_id FROM cards WHERE card_id = $1 FOR UPDATE")
                .bind(descendant_id.0),
        )
        .await
        .unwrap();

    let child_id = CardId::new();
    let create_task = tokio::spawn({
        let card_service = card_service.clone();
        async move {
            card_service
                .create_runtime_card(
                    runtime_card(child_id, vec![descendant_id, root_id]),
                    provenance,
                    &AuthCtx::System,
                )
                .await
        }
    });
    let mut creation_is_blocked = false;
    for _ in 0..100 {
        let mut api = pool.with_ro("test", "observe_blocked_descendant_parent_create");
        if api
            .fetch_optional(sqlx::query(
                "SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE '%FROM cards%' AND query LIKE '%FOR UPDATE%'",
            ))
            .await
            .unwrap()
            .is_some()
        {
            creation_is_blocked = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        creation_is_blocked,
        "failed to block creation on the descendant"
    );

    let delete_task = tokio::spawn({
        let component_repo = component_repo.clone();
        async move {
            component_repo
                .delete(owner.revision.account_id, component_id.0, 1)
                .await
        }
    });
    let mut deletion_is_blocked = false;
    for _ in 0..100 {
        let mut api = pool.with_ro("test", "observe_descendant_component_delete");
        if api
            .fetch_optional(sqlx::query(
                "SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE '%WITH RECURSIVE to_delete%'",
            ))
            .await
            .unwrap()
            .is_some()
        {
            deletion_is_blocked = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        deletion_is_blocked,
        "failed to block deletion on the runtime descendant"
    );

    blocker.commit().await.unwrap();
    let create_result = tokio::time::timeout(std::time::Duration::from_secs(5), create_task)
        .await
        .expect("runtime creation did not finish after PostgreSQL deadlock detection")
        .unwrap();
    let delete_result = tokio::time::timeout(std::time::Duration::from_secs(5), delete_task)
        .await
        .expect("component deletion did not finish after PostgreSQL deadlock detection")
        .unwrap();

    if let Err(error) = &create_result {
        assert!(
            !matches!(error, CardError::InternalError(_)),
            "runtime derivation versus component deletion must never surface an internal error, but returned {error:?}"
        );
    }
    match delete_result {
        Ok(_) => assert!(
            card_service
                .existing(vec![root_id, descendant_id, child_id])
                .await
                .unwrap()
                .is_empty(),
            "a successful deletion must remove the root and all runtime descendants"
        ),
        Err(ComponentRepoError::ConcurrentModification) => {}
        Err(error) => panic!(
            "runtime derivation versus component deletion must use the component concurrency category, but returned {error:?}"
        ),
    }
}

pub async fn test_environment_deletion_racing_runtime_derivation_from_descendant(deps: &Deps) {
    let TestDb::Postgres(pool) = &deps.test_db else {
        panic!("this race depends on PostgreSQL row-lock and statement-snapshot semantics");
    };
    let pool = pool.clone();
    let services = environment_service_deps(deps);
    let environment_service = services.environment_service.clone();
    let card_service = Arc::new(services.card_service);

    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = environment_service
        .create(
            ApplicationId(app.revision.application_id),
            EnvironmentCreation {
                name: EnvironmentName("environment-runtime-delete-race".to_string()),
                compatibility_check: false,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();
    let default_card_id = deps
        .environment_repo
        .get_default_card_ref_by_environment(env.id.0)
        .await
        .unwrap()
        .unwrap()
        .card_id;

    let descendant_id = CardId::new();
    let mut provenance = runtime_card_provenance();
    provenance.environment_id = env.id;
    card_service
        .create_runtime_card(
            runtime_card(descendant_id, vec![default_card_id]),
            provenance.clone(),
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let mut blocker = pool
        .with_rw("test", "block_environment_runtime_descendant_parent")
        .begin()
        .await
        .unwrap();
    blocker
        .execute(
            sqlx::query("SELECT card_id FROM cards WHERE card_id = $1 FOR UPDATE")
                .bind(descendant_id.0),
        )
        .await
        .unwrap();

    let child_id = CardId::new();
    let create_task = tokio::spawn({
        let card_service = card_service.clone();
        async move {
            card_service
                .create_runtime_card(
                    runtime_card(child_id, vec![descendant_id]),
                    provenance,
                    &AuthCtx::System,
                )
                .await
        }
    });
    let mut creation_is_blocked = false;
    for _ in 0..100 {
        let mut api = pool.with_ro("test", "observe_blocked_environment_child_create");
        if api
            .fetch_optional(sqlx::query(
                "SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE '%FROM cards%' AND query LIKE '%FOR UPDATE%'",
            ))
            .await
            .unwrap()
            .is_some()
        {
            creation_is_blocked = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        creation_is_blocked,
        "failed to block runtime creation on the existing descendant"
    );

    let delete_task = tokio::spawn({
        let environment_service = environment_service.clone();
        async move {
            environment_service
                .delete(env.id, env.revision, &AuthCtx::System)
                .await
        }
    });
    let mut deletion_is_blocked = false;
    for _ in 0..100 {
        let mut api = pool.with_ro("test", "observe_blocked_environment_delete");
        if api
            .fetch_optional(sqlx::query(
                "SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE '%WITH RECURSIVE to_delete%'",
            ))
            .await
            .unwrap()
            .is_some()
        {
            deletion_is_blocked = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        deletion_is_blocked,
        "failed to block environment deletion on the runtime descendant"
    );

    blocker.commit().await.unwrap();
    create_task.await.unwrap().unwrap();
    let delete_result = delete_task.await.unwrap();

    match delete_result {
        Ok(()) => assert!(
            card_service
                .existing(vec![default_card_id, descendant_id, child_id])
                .await
                .unwrap()
                .is_empty(),
            "a successful environment deletion must remove the default-card DAG"
        ),
        Err(EnvironmentError::ConcurrentModification) => assert_eq!(
            card_service
                .existing(vec![default_card_id, descendant_id, child_id])
                .await
                .unwrap(),
            vec![default_card_id, descendant_id, child_id],
            "a rejected environment deletion must roll back the revocation boundary"
        ),
        Err(error) => panic!(
            "runtime derivation versus environment deletion must complete atomically or use the environment concurrency category, but returned {error:?}"
        ),
    }
}

pub async fn test_account_deletion_holds(deps: &Deps) {
    let owner = deps.create_account().await;
    let holder = deps.create_account().await;
    let owner_id = AccountId(owner.revision.account_id);
    let holder_id = AccountId(holder.revision.account_id);

    let placed = deps
        .account_repo
        .place_deletion_hold(AccountDeletionHoldRecord::new(
            owner_id,
            holder_id,
            "first reason".to_string(),
        ))
        .await
        .unwrap();
    let_assert!(Some(placed) = placed);
    check!(placed.reason == "first reason");

    let replaced = deps
        .account_repo
        .place_deletion_hold(AccountDeletionHoldRecord::new(
            owner_id,
            holder_id,
            "second reason".to_string(),
        ))
        .await
        .unwrap();
    let_assert!(Some(replaced) = replaced);
    check!(replaced.reason == "second reason");
    check!(replaced.created_at == placed.created_at);

    let holds = deps
        .account_repo
        .list_deletion_holds(owner.revision.account_id)
        .await
        .unwrap();
    check!(holds == vec![replaced.clone()]);

    let delete_revision = AccountRevisionRecord {
        revision_id: owner.revision.revision_id + 1,
        audit: DeletableRevisionAuditFields::deletion(owner.revision.account_id),
        ..owner.revision.clone()
    };
    let refused = deps.account_repo.delete(delete_revision.clone()).await;
    let_assert!(Err(AccountRepoError::DeletionHeld(held_by)) = refused);
    check!(held_by == vec![replaced]);
    check!(
        deps.account_repo
            .get_by_id(owner.revision.account_id)
            .await
            .unwrap()
            .is_some(),
        "a refused delete must roll back"
    );

    deps.account_repo
        .remove_deletion_hold(owner.revision.account_id, holder.revision.account_id)
        .await
        .unwrap();
    deps.account_repo
        .remove_deletion_hold(owner.revision.account_id, holder.revision.account_id)
        .await
        .unwrap();
    check!(
        deps.account_repo
            .list_deletion_holds(owner.revision.account_id)
            .await
            .unwrap()
            .is_empty()
    );

    let _ = deps.account_repo.delete(delete_revision).await.unwrap();
    check!(
        deps.account_repo
            .get_by_id(owner.revision.account_id)
            .await
            .unwrap()
            .is_none()
    );

    let on_deleted = deps
        .account_repo
        .place_deletion_hold(AccountDeletionHoldRecord::new(
            owner_id,
            holder_id,
            "too late".to_string(),
        ))
        .await
        .unwrap();
    check!(on_deleted.is_none());
}

pub async fn test_oauth2_login_after_account_delete_creates_new_account(deps: &Deps) {
    use golem_common::model::login::OAuth2Provider;
    use golem_registry_service::model::login::ExternalLogin;

    let external_id = new_repo_uuid().to_string();
    let email = format!("login-{external_id}@golem");
    let oauth2 = deps.oauth2_service(ExternalLogin {
        external_id,
        name: Some("Login Test".to_string()),
        email: Some(email.clone()),
        verified_emails: vec![email.clone()],
    });
    let login =
        || oauth2.exchange_external_access_token_for_token(&OAuth2Provider::Github, "token");

    let first = login().await.unwrap();
    check!(login().await.unwrap().account_id == first.account_id);

    let account_service = deps.account_service();
    let account = account_service
        .get(first.account_id, &AuthCtx::System)
        .await
        .unwrap();
    account_service
        .delete(first.account_id, account.revision, &AuthCtx::System)
        .await
        .unwrap();

    let after_delete = login().await.unwrap();
    check!(after_delete.account_id != first.account_id);
    let new_account = account_service
        .get(after_delete.account_id, &AuthCtx::System)
        .await
        .unwrap();
    check!(new_account.email.as_str() == email);
    check!(login().await.unwrap().account_id == after_delete.account_id);
}

/// The auth of a regular user: every account verb on the own account, and nothing else.
fn own_account_auth(account: &AccountExtRevisionRecord) -> AuthCtx {
    use golem_common::model::card::owner::AccountOwnerPattern;
    use golem_common::model::card::recipient::RecipientPattern;
    use golem_common::model::card::{
        AccountResourcePattern, ClassPermissionPattern, EffectiveSurface, PermissionPattern,
    };
    use golem_service_base::model::auth::UserAuthCtx;

    let account_email = AccountEmail::new(account.revision.email.clone());
    let recipient = RecipientPattern::Account {
        account: account_email.clone(),
    };
    let effective_surface = EffectiveSurface::from_grants(
        &[PermissionPattern::Account(ClassPermissionPattern {
            verb: None,
            owner: AccountOwnerPattern::Account {
                account: account_email.clone(),
            },
            recipient: recipient.clone(),
            resource: AccountResourcePattern,
        })],
        &[],
        &[],
        &[],
        &recipient,
    )
    .unwrap();
    AuthCtx::User(UserAuthCtx {
        account_id: AccountId(account.revision.account_id),
        account_email,
        account_plan_id: PlanId(account.revision.plan_id),
        account_roles: BTreeSet::new(),
        effective_surface,
        delegation_surface: None,
        authenticated_by: None,
    })
}

pub async fn test_account_deletion_holds_are_hidden_from_other_users(deps: &Deps) {
    use golem_common::model::account::AccountDeletionHoldCreation;
    use golem_registry_service::services::account::AccountError;

    let owner = deps.create_account().await;
    let holder = deps.create_account().await;
    let other = deps.create_account().await;
    let owner_id = AccountId(owner.revision.account_id);
    let other_id = AccountId(other.revision.account_id);
    deps.account_repo
        .place_deletion_hold(AccountDeletionHoldRecord::new(
            owner_id,
            AccountId(holder.revision.account_id),
            "unpaid overage".to_string(),
        ))
        .await
        .unwrap();
    let account_service = deps.account_service();
    let other_auth = own_account_auth(&other);

    let owner_holds = account_service
        .list_deletion_holds(owner_id, &own_account_auth(&owner))
        .await
        .unwrap();
    check!(owner_holds.len() == 1);

    let listed = account_service
        .list_deletion_holds(owner_id, &other_auth)
        .await;
    let_assert!(Err(AccountError::AccountNotFound(listed_id)) = listed);
    check!(listed_id == owner_id);

    let placed = account_service
        .place_deletion_hold(
            owner_id,
            other_id,
            AccountDeletionHoldCreation {
                reason: "block the delete".to_string(),
            },
            &other_auth,
        )
        .await;
    let_assert!(Err(AccountError::AccountNotFound(_)) = placed);

    let removed = account_service
        .remove_deletion_hold(owner_id, other_id, &other_auth)
        .await;
    let_assert!(Err(AccountError::AccountNotFound(_)) = removed);

    let holds = deps
        .account_repo
        .list_deletion_holds(owner_id.0)
        .await
        .unwrap();
    check!(holds.len() == 1);
}

pub async fn test_create_and_get_account(deps: &Deps) {
    let account = AccountRevisionRecord {
        account_id: new_repo_uuid(),
        revision_id: 0,
        email: new_repo_uuid().to_string(),
        audit: DeletableRevisionAuditFields::new(new_repo_uuid()),
        name: new_repo_uuid().to_string(),
        roles: 0,
        plan_id: deps.test_plan_id(),
    };

    let created_account = deps
        .account_repo
        .create(account.clone(), test_account_root_card(account.account_id))
        .await
        .unwrap();
    compare_created_to_requested_account(&account, &created_account);

    let result_for_same_email = deps
        .account_repo
        .create(
            AccountRevisionRecord {
                account_id: new_repo_uuid(),
                revision_id: 0,
                email: account.email.clone(),
                audit: DeletableRevisionAuditFields::new(new_repo_uuid()),
                name: new_repo_uuid().to_string(),
                roles: 0,
                plan_id: deps.test_plan_id(),
            },
            test_account_root_card(new_repo_uuid()),
        )
        .await;
    let_assert!(Err(AccountRepoError::AccountViolatesUniqueness) = result_for_same_email);

    let requested_account = deps
        .account_repo
        .get_by_id(account.account_id)
        .await
        .unwrap();
    let_assert!(Some(requested_account) = requested_account);
    compare_created_to_requested_account(&account, &requested_account);

    let requested_account = deps
        .account_repo
        .get_by_email(&account.email)
        .await
        .unwrap();
    let_assert!(Some(requested_account) = requested_account);
    compare_created_to_requested_account(&account, &requested_account);
}

pub async fn test_update(deps: &Deps) {
    let account = AccountRevisionRecord {
        account_id: new_repo_uuid(),
        revision_id: 0,
        email: new_repo_uuid().to_string(),
        audit: DeletableRevisionAuditFields::new(new_repo_uuid()),
        name: new_repo_uuid().to_string(),
        roles: 0,
        plan_id: deps.test_plan_id(),
    };

    let created_account = deps
        .account_repo
        .create(account.clone(), test_account_root_card(account.account_id))
        .await
        .unwrap();
    compare_created_to_requested_account(&account, &created_account);

    let updated_account = AccountRevisionRecord {
        revision_id: 1,
        name: "Updated name".to_string(),
        ..account
    };

    let created_updated_account = deps
        .account_repo
        .update(updated_account.clone())
        .await
        .unwrap();

    compare_created_to_requested_account(&updated_account, &created_updated_account);
}

pub async fn test_application_create(deps: &Deps) {
    let now = Timestamp::now();
    let owner = deps.create_account().await;
    let user = deps.create_account().await;
    let app_name = format!("app-name-{}", new_repo_uuid());

    let app = deps
        .application_repo
        .get_by_name(owner.revision.account_id, &app_name)
        .await
        .unwrap();
    assert!(app.is_none());

    let app = deps
        .application_repo
        .create(
            owner.revision.account_id,
            ApplicationRevisionRecord {
                application_id: new_repo_uuid(),
                revision_id: 0,
                name: app_name.clone(),
                audit: DeletableRevisionAuditFields::new(user.revision.account_id),
            },
        )
        .await
        .unwrap();

    check!(app.revision.name == app_name);
    check!(app.account_id == owner.revision.account_id);
    check!(app.revision.audit.created_by == user.revision.account_id);
    check!(app.revision.audit.created_at.as_utc() >= &now);
    check!(app.entity_created_at == app.revision.audit.created_at);
    check!(!app.revision.audit.deleted);

    let app_2 = deps
        .application_repo
        .get_by_name(owner.revision.account_id, &app_name)
        .await
        .unwrap();
    let_assert!(Some(app_2) = app_2);

    check!(app.account_id == app_2.account_id);
    check!(app.entity_created_at == app_2.entity_created_at);
    check!(app.revision == app_2.revision);
}

pub async fn test_application_create_concurrent(deps: &Deps) {
    let owner = deps.create_account().await;
    let user = deps.create_account().await;
    let app_name = format!("app-name-{}", new_repo_uuid());
    let concurrency = 20;

    let results = join_all(
        (0..concurrency)
            .map(|_| async {
                deps.application_repo
                    .create(
                        owner.revision.account_id,
                        ApplicationRevisionRecord {
                            application_id: new_repo_uuid(),
                            revision_id: 0,
                            name: app_name.clone(),
                            audit: DeletableRevisionAuditFields::new(user.revision.account_id),
                        },
                    )
                    .await
            })
            .collect::<Vec<_>>(),
    )
    .await;

    assert_eq!(results.len(), concurrency);
    let created = results.iter().filter(|result| result.is_ok()).count();
    let skipped = results
        .iter()
        .filter(|result| {
            matches!(
                result,
                Err(ApplicationRepoError::ApplicationViolatesUniqueness)
            )
        })
        .count();
    check!(created == 1);
    check!(skipped == concurrency - 1);
}

pub async fn test_application_delete(deps: &Deps) {
    let user = deps.create_account().await;
    let app = deps.create_application(user.revision.account_id).await;

    let deleted_app = ApplicationRevisionRecord {
        revision_id: app.revision.revision_id + 1,
        ..app.revision.clone()
    };

    let _ = deps
        .application_repo
        .delete(deleted_app.clone())
        .await
        .unwrap();

    let get_by_id = deps
        .application_repo
        .get_by_id(app.revision.application_id)
        .await
        .unwrap();
    assert!(get_by_id.is_none());
    let get_by_name = deps
        .application_repo
        .get_by_name(user.revision.account_id, &app.revision.name)
        .await
        .unwrap();
    assert!(get_by_name.is_none());

    // Delete app again, should fail
    {
        let result = deps.application_repo.delete(deleted_app).await;
        assert!(let Err(ApplicationRepoError::ConcurrentModification) = result);
    }

    let new_app_with_same_name = deps
        .application_repo
        .create(
            user.revision.account_id,
            ApplicationRevisionRecord {
                application_id: new_repo_uuid(),
                revision_id: 0,
                name: app.revision.name.clone(),
                audit: DeletableRevisionAuditFields::new(user.revision.account_id),
            },
        )
        .await
        .unwrap();

    check!(new_app_with_same_name.revision.name == app.revision.name);
    check!(new_app_with_same_name.revision.application_id != app.revision.application_id);
}

pub async fn test_environment_create(deps: &Deps) {
    let user = deps.create_account().await;
    let app = deps.create_application(user.revision.account_id).await;

    let env_name = "local";

    assert!(
        deps.environment_repo
            .get_by_name(app.revision.application_id, env_name)
            .await
            .unwrap()
            .is_none()
    );

    let revision_0 = EnvironmentRevisionRecord {
        environment_id: new_repo_uuid(),
        name: env_name.to_string(),
        revision_id: 0,
        audit: DeletableRevisionAuditFields::new(user.revision.account_id),
        compatibility_check: false,
        tool_compatibility_mode: "structural-subtype".to_string(),
        version_check: false,
        security_overrides: false,
        hash: SqlBlake3Hash::empty(),
    }
    .with_updated_hash()
    .unwrap();

    let env = deps
        .environment_repo
        .create(
            app.revision.application_id,
            revision_0.clone(),
            test_environment_default_card_record(revision_0.environment_id),
        )
        .await
        .unwrap();

    check!(env.application_id == app.revision.application_id);
    check!(env.revision == revision_0);

    let env_by_name = deps
        .environment_repo
        .get_by_name(app.revision.application_id, env_name)
        .await
        .unwrap();
    let_assert!(Some(env_by_name) = env_by_name);
    check!(env.application_id == env_by_name.application_id);
    check!(env.revision == env_by_name.revision);

    let env_by_id = deps
        .environment_repo
        .get_by_id(env.revision.environment_id, false)
        .await
        .unwrap();
    let_assert!(Some(env_by_id) = env_by_id);
    check!(env.application_id == env_by_id.application_id);
    check!(env.revision == env_by_id.revision);
}

pub async fn test_environment_service_persists_and_updates_tool_compatibility_mode(deps: &Deps) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let services = environment_service_deps(deps);
    let application_id = ApplicationId(app.revision.application_id);

    let nominal = services
        .environment_service
        .create(
            application_id,
            EnvironmentCreation {
                name: EnvironmentName("nominal-policy".to_string()),
                compatibility_check: false,
                tool_compatibility_mode: ToolCompatibilityMode::Nominal,
                version_check: false,
                security_overrides: false,
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();
    let default_mode = services
        .environment_service
        .create(
            application_id,
            EnvironmentCreation {
                name: EnvironmentName("default-policy".to_string()),
                compatibility_check: false,
                tool_compatibility_mode: ToolCompatibilityMode::default(),
                version_check: false,
                security_overrides: false,
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();
    check!(nominal.tool_compatibility_mode == ToolCompatibilityMode::Nominal);
    check!(default_mode.tool_compatibility_mode == ToolCompatibilityMode::StructuralSubtype);

    let nominal_record = deps
        .environment_repo
        .get_by_id(nominal.id.0, false)
        .await
        .unwrap()
        .unwrap();
    let strict = services
        .environment_service
        .update(
            nominal.id,
            EnvironmentUpdate {
                current_revision: nominal.revision,
                name: None,
                compatibility_check: None,
                tool_compatibility_mode: Some(ToolCompatibilityMode::StrictEquality),
                version_check: None,
                security_overrides: None,
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();
    check!(strict.tool_compatibility_mode == ToolCompatibilityMode::StrictEquality);

    let strict_record = deps
        .environment_repo
        .get_by_id(nominal.id.0, false)
        .await
        .unwrap()
        .unwrap();
    check!(nominal_record.revision.hash != strict_record.revision.hash);
    check!(strict_record.revision.tool_compatibility_mode == "strict-equality");

    let after_unrelated_update = services
        .environment_service
        .update(
            nominal.id,
            EnvironmentUpdate {
                current_revision: strict.revision,
                name: None,
                compatibility_check: Some(true),
                tool_compatibility_mode: None,
                version_check: None,
                security_overrides: None,
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();
    check!(after_unrelated_update.tool_compatibility_mode == ToolCompatibilityMode::StrictEquality);

    let fetched = services
        .environment_service
        .get(nominal.id, false, &AuthCtx::System)
        .await
        .unwrap();
    check!(fetched.tool_compatibility_mode == ToolCompatibilityMode::StrictEquality);
    let listed = services
        .environment_service
        .list_in_application(application_id, &AuthCtx::System)
        .await
        .unwrap();
    check!(
        listed
            .iter()
            .find(|environment| environment.id == nominal.id)
            .unwrap()
            .tool_compatibility_mode
            == ToolCompatibilityMode::StrictEquality
    );
    check!(
        listed
            .iter()
            .find(|environment| environment.id == default_mode.id)
            .unwrap()
            .tool_compatibility_mode
            == ToolCompatibilityMode::StructuralSubtype
    );
}

pub async fn test_environment_list_visible_to_account_uses_visibility_filter(deps: &Deps) {
    let owner_1 = deps
        .create_account_with_email("visibility-owner-1@golem")
        .await;
    let owner_2 = deps
        .create_account_with_email("visibility-owner-2@golem")
        .await;

    let app_1 = deps.create_application(owner_1.revision.account_id).await;
    let app_2 = deps.create_application(owner_1.revision.account_id).await;
    let app_3 = deps.create_application(owner_2.revision.account_id).await;

    let env_1 = deps.create_env(app_1.revision.application_id).await;
    let env_2 = deps.create_env(app_2.revision.application_id).await;
    let env_3 = deps.create_env(app_3.revision.application_id).await;

    let account_filter =
        EnvironmentVisibilityFilter::from_scopes([EnvironmentVisibilityScope::account(
            owner_1.revision.email.clone(),
        )]);
    let account_filtered = environment_ids(
        deps.environment_repo
            .list_visible_to_account(new_repo_uuid(), &account_filter, None, None, None)
            .await
            .unwrap(),
    );
    check!(
        account_filtered
            == BTreeSet::from([env_1.revision.environment_id, env_2.revision.environment_id])
    );

    let account_filter_with_request_filters = environment_ids(
        deps.environment_repo
            .list_visible_to_account(
                new_repo_uuid(),
                &account_filter,
                Some(&owner_1.revision.email),
                Some(&app_2.revision.name),
                None,
            )
            .await
            .unwrap(),
    );
    check!(account_filter_with_request_filters == BTreeSet::from([env_2.revision.environment_id]));

    let application_filter =
        EnvironmentVisibilityFilter::from_scopes([EnvironmentVisibilityScope::application(
            owner_1.revision.email.clone(),
            app_1.revision.name.clone(),
            None,
        )]);
    let application_filtered = environment_ids(
        deps.environment_repo
            .list_visible_to_account(new_repo_uuid(), &application_filter, None, None, None)
            .await
            .unwrap(),
    );
    check!(application_filtered == BTreeSet::from([env_1.revision.environment_id]));

    let environment_filter =
        EnvironmentVisibilityFilter::from_scopes([EnvironmentVisibilityScope::application(
            owner_2.revision.email.clone(),
            app_3.revision.name.clone(),
            Some(env_3.revision.name.clone()),
        )]);
    let environment_filtered = environment_ids(
        deps.environment_repo
            .list_visible_to_account(new_repo_uuid(), &environment_filter, None, None, None)
            .await
            .unwrap(),
    );
    check!(environment_filtered == BTreeSet::from([env_3.revision.environment_id]));

    let none_filtered = deps
        .environment_repo
        .list_visible_to_account(
            new_repo_uuid(),
            &EnvironmentVisibilityFilter::None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    check!(none_filtered.is_empty());

    let all_with_request_account_filter = environment_ids(
        deps.environment_repo
            .list_visible_to_account(
                new_repo_uuid(),
                &EnvironmentVisibilityFilter::All,
                Some(&owner_2.revision.email),
                None,
                None,
            )
            .await
            .unwrap(),
    );
    check!(all_with_request_account_filter == BTreeSet::from([env_3.revision.environment_id]));
}

fn environment_ids(
    records: Vec<golem_registry_service::repo::model::environment::EnvironmentWithDetailsRecord>,
) -> BTreeSet<Uuid> {
    records
        .into_iter()
        .map(|record| record.environment_id)
        .collect()
}

struct TestAgentSecret {
    owner: AccountExtRevisionRecord,
    app: ApplicationExtRevisionRecord,
    env: EnvironmentExtRevisionRecord,
    id: AgentSecretId,
    path: CanonicalAgentSecretPath,
}

async fn create_test_agent_secret(deps: &Deps) -> TestAgentSecret {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let id = AgentSecretId::new();
    let path = CanonicalAgentSecretPath(vec![format!("secret-{}", new_repo_uuid())]);

    let _ = deps
        .agent_secret_repo
        .create(AgentSecretCreationRecord::new(
            id,
            EnvironmentId(env.revision.environment_id),
            AgentSecretOwner::Environment,
            path.clone(),
            SchemaGraph::empty(),
            None,
            vec![],
            AccountId(owner.revision.account_id),
        ))
        .await
        .unwrap();

    TestAgentSecret {
        owner,
        app,
        env,
        id,
        path,
    }
}

async fn get_agent_secret_initial_revision(
    deps: &Deps,
    secret: &TestAgentSecret,
    include_deleted: bool,
) -> bool {
    deps.agent_secret_repo
        .get_revision(
            secret.env.revision.environment_id,
            &AgentSecretOwner::Environment,
            secret.id,
            secret.path.0.clone(),
            AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
            if include_deleted {
                AgentSecretReadMode::Historical
            } else {
                AgentSecretReadMode::Live
            },
        )
        .await
        .unwrap()
        .is_some()
}

pub async fn test_agent_secret_get_revision_include_deleted(deps: &Deps) {
    let secret = create_test_agent_secret(deps).await;
    check!(get_agent_secret_initial_revision(deps, &secret, false).await);
    check!(get_agent_secret_initial_revision(deps, &secret, true).await);

    let secret = create_test_agent_secret(deps).await;
    let deleted_revision = AgentSecretRevision::INITIAL.next().unwrap();
    let _ = deps
        .agent_secret_repo
        .delete(
            AgentSecretRevisionRecord::delete(
                secret.id,
                AgentSecretRevision::INITIAL,
                AccountId(secret.owner.revision.account_id),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    check!(!get_agent_secret_initial_revision(deps, &secret, false).await);
    check!(get_agent_secret_initial_revision(deps, &secret, true).await);
    check!(
        deps.agent_secret_repo
            .get_revision(
                secret.env.revision.environment_id,
                &AgentSecretOwner::Environment,
                secret.id,
                secret.path.0.clone(),
                AgentSecretRevisionSelector::Fixed(deleted_revision),
                AgentSecretReadMode::Historical,
            )
            .await
            .unwrap()
            .is_none()
    );

    let secret = create_test_agent_secret(deps).await;
    let _ = deps
        .environment_repo
        .delete(EnvironmentRevisionRecord {
            revision_id: secret.env.revision.revision_id + 1,
            ..secret.env.revision.clone()
        })
        .await
        .unwrap();
    check!(!get_agent_secret_initial_revision(deps, &secret, false).await);
    check!(get_agent_secret_initial_revision(deps, &secret, true).await);

    let secret = create_test_agent_secret(deps).await;
    let _ = deps
        .application_repo
        .delete(ApplicationRevisionRecord {
            revision_id: secret.app.revision.revision_id + 1,
            ..secret.app.revision.clone()
        })
        .await
        .unwrap();
    check!(!get_agent_secret_initial_revision(deps, &secret, false).await);
    check!(get_agent_secret_initial_revision(deps, &secret, true).await);

    let secret = create_test_agent_secret(deps).await;
    let _ = deps
        .account_repo
        .delete(AccountRevisionRecord {
            revision_id: secret.owner.revision.revision_id + 1,
            ..secret.owner.revision.clone()
        })
        .await
        .unwrap();
    check!(!get_agent_secret_initial_revision(deps, &secret, false).await);
    check!(get_agent_secret_initial_revision(deps, &secret, true).await);
}

pub async fn test_agent_secret_owner_identity(deps: &Deps) {
    use golem_registry_service::repo::model::agent_secrets::AgentSecretRepoError;

    let context = create_test_agent_secret(deps).await;
    let agent_id = AgentId::from_parts(7, 1);
    let owners = [
        AgentSecretOwner::Environment,
        AgentSecretOwner::Agent {
            agent_id,
            fingerprint: AgentFingerprint(new_repo_uuid()),
        },
        AgentSecretOwner::Agent {
            agent_id,
            fingerprint: AgentFingerprint(new_repo_uuid()),
        },
        AgentSecretOwner::Tool {
            tool_name: ToolName::try_from("t").unwrap(),
        },
    ];
    for owner in owners {
        let mut creation = agent_secret_creation(&context, owner.clone(), "stripe");
        let id = AgentSecretId(creation.revision.agent_secret_id);
        let _ = deps
            .agent_secret_repo
            .create(creation.clone())
            .await
            .unwrap();
        creation.revision.agent_secret_id = new_repo_uuid();
        assert!(matches!(
            deps.agent_secret_repo.create(creation.clone()).await,
            Err(AgentSecretRepoError::SecretViolatesUniqueness)
        ));
        let found = deps
            .agent_secret_repo
            .get_by_id(id.0)
            .await
            .unwrap()
            .unwrap();
        assert!(AgentSecretOwner::try_from(&found.agent_secret.owner).unwrap() == owner);
        assert!(
            deps.agent_secret_repo
                .get_revision(
                    context.env.revision.environment_id,
                    &AgentSecretOwner::Tool {
                        tool_name: ToolName::try_from("wrong").unwrap()
                    },
                    id,
                    creation.path.0.clone(),
                    AgentSecretRevisionSelector::Current,
                    AgentSecretReadMode::Live
                )
                .await
                .unwrap()
                .is_none()
        );
        if matches!(
            owner,
            AgentSecretOwner::Environment | AgentSecretOwner::Agent { .. }
        ) {
            let _ = deps
                .agent_secret_repo
                .delete(
                    AgentSecretRevisionRecord::delete(
                        id,
                        AgentSecretRevision::INITIAL,
                        AccountId(context.owner.revision.account_id),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            let _ = deps.agent_secret_repo.create(creation).await.unwrap();
        }
    }
}

fn agent_secret_creation(
    context: &TestAgentSecret,
    owner: AgentSecretOwner,
    path: &str,
) -> AgentSecretCreationRecord {
    let destinations = if owner == AgentSecretOwner::Environment {
        vec!["https://a.example.com".parse().unwrap()]
    } else {
        vec![]
    };
    AgentSecretCreationRecord::new(
        AgentSecretId::new(),
        EnvironmentId(context.env.revision.environment_id),
        owner,
        CanonicalAgentSecretPath(vec![path.to_string()]),
        SchemaGraph::anonymous(SchemaType::string()),
        Some(SchemaValue::String("original".to_string())),
        destinations,
        AccountId(context.owner.revision.account_id),
    )
}

pub async fn test_agent_secret_owner_constraints(deps: &Deps) {
    let context = create_test_agent_secret(deps).await;
    let id = context.id.0;
    // Copy valid non-owner fields so each insert isolates one owner-field constraint.
    let cases = [
        ("'agent', $2, $2, 7, 't'", false),
        ("'environment', $2, NULL, NULL, NULL", false),
        ("'agent', $2, NULL, 7, NULL", false),
        ("'environment', NULL, NULL, NULL, NULL", true),
        ("'agent', $2, $2, 7, NULL", true),
        ("'tool', NULL, NULL, NULL, 't'", true),
    ];
    for (fields, valid) in cases {
        let inserted_id = AgentId::from_parts(7, new_repo_uuid().as_u64_pair().1.into()).0;
        let sql = format!(
            "INSERT INTO agent_secrets (agent_secret_id, environment_id, path, agent_secret_data, created_at, updated_at, deleted_at, modified_by, current_revision_id, owner_kind, agent_id, agent_fingerprint, agent_type, tool_name) SELECT $2, environment_id, $3, agent_secret_data, created_at, updated_at, deleted_at, modified_by, current_revision_id, {fields} FROM agent_secrets WHERE agent_secret_id = $1"
        );
        let result = match &deps.test_db {
            TestDb::Postgres(pool) => pool
                .with_rw("test", "invalid_secret_owner")
                .execute(
                    sqlx::query(&sql)
                        .bind(id)
                        .bind(inserted_id)
                        .bind(sqlx::types::Json(vec!["invalid-owner"])),
                )
                .await
                .map(|result| result.rows_affected()),
            TestDb::Sqlite(pool) => pool
                .with_rw("test", "invalid_secret_owner")
                .execute(
                    sqlx::query(&sql)
                        .bind(id)
                        .bind(inserted_id)
                        .bind(sqlx::types::Json(vec!["invalid-owner"])),
                )
                .await
                .map(|result| result.rows_affected()),
        };
        if valid {
            assert_eq!(result.unwrap(), 1, "owner fields {fields}");
        } else {
            assert!(result.is_err(), "owner fields {fields}: {result:?}");
        }
    }
    // The DB cannot verify the tag embedded in an issued ID; row decoding must do so.
    let sql = "UPDATE agent_secrets SET owner_kind = 'agent', agent_id = $2, agent_fingerprint = $2, agent_type = 8 WHERE agent_secret_id = $1";
    match &deps.test_db {
        TestDb::Postgres(pool) => pool
            .with_rw("test", "mismatched_secret_owner")
            .execute(sqlx::query(sql).bind(id).bind(AgentId::from_parts(7, 1).0))
            .await
            .map(|_| ())
            .unwrap(),
        TestDb::Sqlite(pool) => pool
            .with_rw("test", "mismatched_secret_owner")
            .execute(sqlx::query(sql).bind(id).bind(AgentId::from_parts(7, 1).0))
            .await
            .map(|_| ())
            .unwrap(),
    };
    assert!(deps.agent_secret_repo.get_by_id(id).await.is_err());
}

pub async fn test_agent_secret_principal_destinations(deps: &Deps) {
    use golem_registry_service::repo::model::agent_secrets::{
        AgentSecretDestinations, AgentSecretRepoError,
    };
    use golem_registry_service::services::registry_change_notifier::RequiresNotificationSignalExt;

    let context = create_test_agent_secret(deps).await;
    let notifier = deps.test_registry_change_notifier();
    for owner in [
        AgentSecretOwner::Agent {
            agent_id: AgentId::from_parts(7, 1),
            fingerprint: AgentFingerprint(new_repo_uuid()),
        },
        AgentSecretOwner::Tool {
            tool_name: ToolName::try_from("t").unwrap(),
        },
    ] {
        let creation = agent_secret_creation(&context, owner, "stripe");
        let id = AgentSecretId(creation.revision.agent_secret_id);
        let nonempty = AgentSecretDestinations::Set(vec!["https://a.example.com".parse().unwrap()]);
        let mut invalid = creation.clone();
        invalid.revision.destinations = nonempty.clone();
        assert!(matches!(
            deps.agent_secret_repo.create(invalid).await,
            Err(AgentSecretRepoError::DestinationsRequireEnvironmentOwner)
        ));
        assert!(
            deps.agent_secret_repo
                .get_by_id(id.0)
                .await
                .unwrap()
                .is_none()
        );

        let created = deps
            .agent_secret_repo
            .create(creation)
            .await
            .unwrap()
            .signal_new_events_available(notifier.as_ref());
        let empty = AgentSecretDestinations::Set(vec![]);
        assert_eq!(created.revision.destinations, empty);
        let mut revision = created.revision.clone();
        revision.revision_id += 1;
        revision.destinations = nonempty.clone();
        assert!(matches!(
            deps.agent_secret_repo.update(revision.clone()).await,
            Err(AgentSecretRepoError::DestinationsRequireEnvironmentOwner)
        ));
        let unchanged = deps
            .agent_secret_repo
            .get_by_id(id.0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.agent_secret.revision, created.revision);

        for destinations in [empty.clone(), AgentSecretDestinations::Copy] {
            revision.destinations = destinations;
            let updated = deps
                .agent_secret_repo
                .update(revision.clone())
                .await
                .unwrap()
                .signal_new_events_available(notifier.as_ref());
            assert_eq!(updated.revision.destinations, empty);
            revision.revision_id += 1;
        }
        let deletion = AgentSecretRevisionRecord::delete(
            id,
            (revision.revision_id - 1).try_into().unwrap(),
            AccountId(context.owner.revision.account_id),
        )
        .unwrap();
        let mut invalid_deletion = deletion.clone();
        invalid_deletion.destinations = nonempty;
        assert!(matches!(
            deps.agent_secret_repo.delete(invalid_deletion).await,
            Err(AgentSecretRepoError::DestinationsRequireEnvironmentOwner)
        ));
        let deleted = deps
            .agent_secret_repo
            .delete(deletion)
            .await
            .unwrap()
            .signal_new_events_available(notifier.as_ref());
        assert_eq!(deleted.revision.destinations, empty);
    }
}

pub async fn test_agent_secret_revision_destinations(deps: &Deps) {
    use golem_registry_service::repo::model::agent_secrets::AgentSecretDestinations;

    let context = create_test_agent_secret(deps).await;
    let creation = agent_secret_creation(&context, AgentSecretOwner::Environment, "stripe");
    let id = AgentSecretId(creation.revision.agent_secret_id);
    let mut revision = creation.revision.clone();
    let _ = deps.agent_secret_repo.create(creation).await.unwrap();
    revision.revision_id += 1;
    revision.destinations = AgentSecretDestinations::Set(vec![
        "HTTPS://B.EXAMPLE.COM.:443/".parse().unwrap(),
        "https://b.example.com".parse().unwrap(),
    ]);
    let _ = deps
        .agent_secret_repo
        .update(revision.clone())
        .await
        .unwrap();
    revision.revision_id += 1;
    revision.destinations = AgentSecretDestinations::Copy;
    revision.agent_secret_revision_data = Blob::new(
        golem_registry_service::repo::model::agent_secrets::AgentSecretRevisionData {
            secret_value: Some(SchemaValue::String("changed".to_string())),
        },
    );
    let _ = deps
        .agent_secret_repo
        .update(revision.clone())
        .await
        .unwrap();
    for (offset, destination, value) in [
        (0, "https://a.example.com", "original"),
        (1, "https://b.example.com", "original"),
        (2, "https://b.example.com", "changed"),
    ] {
        let mut expected_revision = AgentSecretRevision::INITIAL;
        for _ in 0..offset {
            expected_revision = expected_revision.next().unwrap();
        }
        let found = deps
            .agent_secret_repo
            .get_revision(
                context.env.revision.environment_id,
                &AgentSecretOwner::Environment,
                id,
                vec!["stripe".to_string()],
                AgentSecretRevisionSelector::Fixed(expected_revision),
                AgentSecretReadMode::Live,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            found.revision.destinations
                == AgentSecretDestinations::Set(vec![destination.parse().unwrap()])
        );
        assert!(
            found
                .revision
                .agent_secret_revision_data
                .value()
                .secret_value
                == Some(SchemaValue::String(value.to_string()))
        );
    }
    let current = deps
        .agent_secret_repo
        .get_revision(
            context.env.revision.environment_id,
            &AgentSecretOwner::Environment,
            id,
            vec!["stripe".to_string()],
            AgentSecretRevisionSelector::Current,
            AgentSecretReadMode::Live,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(current.revision.revision_id == revision.revision_id);
    let mut deletion = AgentSecretRevisionRecord::delete(
        id,
        current.revision.revision_id.try_into().unwrap(),
        AccountId(context.owner.revision.account_id),
    )
    .unwrap();
    // Deletion strips destinations even when its caller supplies Copy.
    deletion.destinations = AgentSecretDestinations::Copy;
    let deletion_revision = deletion.revision_id.try_into().unwrap();
    let _ = deps.agent_secret_repo.delete(deletion).await.unwrap();
    for mode in [AgentSecretReadMode::Live, AgentSecretReadMode::Historical] {
        for selector in [
            AgentSecretRevisionSelector::Current,
            AgentSecretRevisionSelector::Fixed(deletion_revision),
            AgentSecretRevisionSelector::Fixed(deletion_revision.next().unwrap()),
        ] {
            assert!(
                deps.agent_secret_repo
                    .get_revision(
                        context.env.revision.environment_id,
                        &AgentSecretOwner::Environment,
                        id,
                        vec!["stripe".to_string()],
                        selector,
                        mode
                    )
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        let old = deps
            .agent_secret_repo
            .get_revision(
                context.env.revision.environment_id,
                &AgentSecretOwner::Environment,
                id,
                vec!["stripe".to_string()],
                AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
                mode,
            )
            .await
            .unwrap();
        if mode == AgentSecretReadMode::Historical {
            let old = old.unwrap();
            assert_eq!(
                old.revision.agent_secret_revision_data.value().secret_value,
                Some(SchemaValue::String("original".to_string()))
            );
            assert_eq!(
                old.revision.destinations,
                AgentSecretDestinations::Set(vec!["https://a.example.com".parse().unwrap()])
            );
        } else {
            assert!(old.is_none());
        }
    }
    let sql = "SELECT destinations FROM agent_secret_revisions WHERE agent_secret_id = $1 AND revision_id = $2";
    let (destinations,): (sqlx::types::Json<Vec<String>>,) = match &deps.test_db {
        TestDb::Postgres(pool) => pool
            .with_ro("test", "deleted_secret_destinations")
            .fetch_one_as(
                sqlx::query_as(sql)
                    .bind(id.0)
                    .bind(revision.revision_id + 1),
            )
            .await
            .unwrap(),
        TestDb::Sqlite(pool) => pool
            .with_ro("test", "deleted_secret_destinations")
            .fetch_one_as(
                sqlx::query_as(sql)
                    .bind(id.0)
                    .bind(revision.revision_id + 1),
            )
            .await
            .unwrap(),
    };
    assert!(destinations.0.is_empty());
}

pub async fn test_agent_secret_owner_lookups(deps: &Deps) {
    let context = create_test_agent_secret(deps).await;
    let agent_id = AgentId::from_parts(7, 1);
    let fingerprint = AgentFingerprint(new_repo_uuid());
    let owner = AgentSecretOwner::Agent {
        agent_id,
        fingerprint,
    };
    let variants = [
        (owner.clone(), "stripe", false),
        (owner.clone(), "second", false),
        (
            AgentSecretOwner::Agent {
                agent_id,
                fingerprint: AgentFingerprint(new_repo_uuid()),
            },
            "stripe",
            false,
        ),
        (
            AgentSecretOwner::Agent {
                agent_id: AgentId::from_parts(7, 2),
                fingerprint,
            },
            "stripe",
            false,
        ),
        (
            AgentSecretOwner::Agent {
                agent_id: AgentId::from_parts(8, 1),
                fingerprint,
            },
            "stripe",
            false,
        ),
        (owner.clone(), "deleted", true),
        (
            AgentSecretOwner::Tool {
                tool_name: ToolName::try_from("t").unwrap(),
            },
            "stripe",
            false,
        ),
        (AgentSecretOwner::Environment, "stripe", false),
    ];
    let mut ids = vec![];
    for (owner, path, deleted) in variants {
        let creation = agent_secret_creation(&context, owner, path);
        let id = AgentSecretId(creation.revision.agent_secret_id);
        let _ = deps.agent_secret_repo.create(creation).await.unwrap();
        if deleted {
            let _ = deps
                .agent_secret_repo
                .delete(
                    AgentSecretRevisionRecord::delete(
                        id,
                        AgentSecretRevision::INITIAL,
                        AccountId(context.owner.revision.account_id),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
        }
        ids.push(id.0);
    }
    let other = create_test_agent_secret(deps).await;
    let _ = deps
        .agent_secret_repo
        .create(agent_secret_creation(&other, owner, "stripe"))
        .await
        .unwrap();
    let row_ids = |rows: Vec<
        golem_registry_service::repo::model::agent_secrets::AgentSecretExtRevisionRecord,
    >| {
        rows.into_iter()
            .map(|r| r.revision.agent_secret_id)
            .collect::<BTreeSet<_>>()
    };
    let env = context.env.revision.environment_id;
    assert!(
        row_ids(
            deps.agent_secret_repo
                .get_for_agent_owner(env, agent_id, fingerprint)
                .await
                .unwrap()
        ) == BTreeSet::from([ids[0], ids[1]])
    );
    assert!(
        row_ids(
            deps.agent_secret_repo
                .get_for_agent_type(env, agent_id.type_id().unwrap())
                .await
                .unwrap()
        ) == BTreeSet::from([ids[0], ids[1], ids[2], ids[3]])
    );
    assert!(
        row_ids(
            deps.agent_secret_repo
                .get_for_environment(env)
                .await
                .unwrap()
        ) == BTreeSet::from([context.id.0, ids[7]])
    );
    assert!(
        deps.agent_secret_repo
            .get_for_environment_and_path(env, vec!["stripe".to_string()])
            .await
            .unwrap()
            .unwrap()
            .revision
            .agent_secret_id
            == ids[7]
    );
    assert!(
        deps.agent_secret_repo
            .get_for_environment_and_path(env, vec!["second".to_string()])
            .await
            .unwrap()
            .is_none()
    );
}

pub async fn test_agent_secret_environment_restore(deps: &Deps) {
    use golem_registry_service::repo::model::agent_secrets::AgentSecretDestinations;
    let context = create_test_agent_secret(deps).await;
    let owners = [
        (
            AgentSecretOwner::Environment,
            vec!["https://a.example.com".parse().unwrap()],
        ),
        (
            AgentSecretOwner::Agent {
                agent_id: AgentId::from_parts(7, 1),
                fingerprint: AgentFingerprint(new_repo_uuid()),
            },
            vec![],
        ),
    ];
    let mut ids = vec![];
    for (owner, _) in &owners {
        let creation = agent_secret_creation(&context, owner.clone(), "stripe");
        ids.push(AgentSecretId(creation.revision.agent_secret_id));
        let _ = deps.agent_secret_repo.create(creation).await.unwrap();
    }
    let _ = deps
        .environment_repo
        .delete(EnvironmentRevisionRecord {
            revision_id: context.env.revision.revision_id + 1,
            ..context.env.revision.clone()
        })
        .await
        .unwrap();
    for restored in [false, true] {
        if restored {
            let sql = "UPDATE environments SET deleted_at = NULL WHERE environment_id = $1";
            match &deps.test_db {
                TestDb::Postgres(pool) => pool
                    .with_rw("test", "restore_environment")
                    .execute(sqlx::query(sql).bind(context.env.revision.environment_id))
                    .await
                    .map(|_| ())
                    .unwrap(),
                TestDb::Sqlite(pool) => pool
                    .with_rw("test", "restore_environment")
                    .execute(sqlx::query(sql).bind(context.env.revision.environment_id))
                    .await
                    .map(|_| ())
                    .unwrap(),
            };
        }
        for ((owner, destinations), id) in owners.iter().zip(&ids) {
            for mode in [AgentSecretReadMode::Live, AgentSecretReadMode::Historical] {
                let found = deps
                    .agent_secret_repo
                    .get_revision(
                        context.env.revision.environment_id,
                        owner,
                        *id,
                        vec!["stripe".to_string()],
                        AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
                        mode,
                    )
                    .await
                    .unwrap();
                if restored || mode == AgentSecretReadMode::Historical {
                    let found = found.unwrap();
                    assert!(
                        found
                            .revision
                            .agent_secret_revision_data
                            .value()
                            .secret_value
                            == Some(SchemaValue::String("original".to_string()))
                    );
                    assert_eq!(
                        found.revision.destinations,
                        AgentSecretDestinations::Set(destinations.clone())
                    );
                } else {
                    assert!(found.is_none());
                }
            }
        }
    }
}

pub async fn volume_catalog_revisions(deps: &Deps) {
    use futures::StreamExt;
    use std::time::Duration;

    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let first = deps.create_env(app.revision.application_id).await;
    let second = deps.create_env(app.revision.application_id).await;
    let first = EnvironmentId(first.revision.environment_id);
    let second = EnvironmentId(second.revision.environment_id);
    let actor = AccountId(owner.revision.account_id);
    let repo: Box<dyn VolumeRepo> = match &deps.test_db {
        TestDb::Postgres(pool) => Box::new(DbVolumeRepo::new(pool.clone())),
        TestDb::Sqlite(pool) => Box::new(DbVolumeRepo::new(pool.clone())),
    };
    let mut config = VolumeConfig {
        kind: VolumeKind::S3,
        endpoint: None,
        bucket: "first-bucket".to_string(),
        prefix: "corpus/".to_string(),
        region: "us-east-1".to_string(),
        auth: VolumeAuthPath(AgentSecretPath(vec!["awsKeys".into()])),
    };
    let original = repo.create(first, "corpus", &config, actor).await.unwrap();
    config.bucket = "second-bucket".to_string();
    let other = repo.create(second, "corpus", &config, actor).await.unwrap();
    assert_ne!(other.id, original.id);
    assert_eq!(repo.get(second, "corpus").await.unwrap().unwrap(), other);
    repo.delete(second, other.id, other.revision, actor)
        .await
        .unwrap();
    assert!(
        repo.get(second, "corpus").await.unwrap().is_none(),
        "successful delete must retire corpus in the second environment"
    );

    let mut failing = config.clone();
    failing.bucket = "reject-revision-insert".into();
    let trigger = |sql: &'static str, sqlite_sql: &'static str| async move {
        match &deps.test_db {
            TestDb::Postgres(pool) => {
                pool.with_rw("volume-test", "trigger")
                    .execute(sqlx::query(sql))
                    .await
                    .unwrap();
            }
            TestDb::Sqlite(pool) => {
                pool.with_rw("volume-test", "trigger")
                    .execute(sqlx::query(sqlite_sql))
                    .await
                    .unwrap();
            }
        };
    };
    trigger(
        "CREATE FUNCTION reject_volume_revision() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'fixture rejected volume revision'; END; $$",
        "CREATE TRIGGER reject_volume_revision BEFORE INSERT ON volume_revisions WHEN json_extract(NEW.config, '$.bucket') = 'reject-revision-insert' BEGIN SELECT RAISE(ABORT, 'fixture rejected volume revision'); END",
    ).await;
    if let TestDb::Postgres(pool) = &deps.test_db {
        pool.with_rw("volume-test", "trigger").execute(sqlx::query("CREATE TRIGGER reject_volume_revision BEFORE INSERT ON volume_revisions FOR EACH ROW WHEN ((NEW.config::jsonb ->> 'bucket') = 'reject-revision-insert') EXECUTE FUNCTION reject_volume_revision()")).await.unwrap();
    }
    assert!(matches!(
        repo.create(first, "contested", &failing, actor).await,
        Err(VolumeRepoError::Internal(_))
    ));
    assert!(repo.get(first, "contested").await.unwrap().is_none());
    let count: (i64,) = match &deps.test_db {
        TestDb::Postgres(pool) => pool
            .with_ro("volume-test", "absent")
            .fetch_one_as(
                sqlx::query_as(
                    "SELECT COUNT(*) FROM volumes WHERE environment_id = $1 AND name = 'contested'",
                )
                .bind(first.0),
            )
            .await
            .unwrap(),
        TestDb::Sqlite(pool) => pool
            .with_ro("volume-test", "absent")
            .fetch_one_as(
                sqlx::query_as(
                    "SELECT COUNT(*) FROM volumes WHERE environment_id = $1 AND name = 'contested'",
                )
                .bind(first.0),
            )
            .await
            .unwrap(),
    };
    assert_eq!(count.0, 0);
    assert!(matches!(
        repo.update(first, original.id, original.revision, &failing, actor)
            .await,
        Err(VolumeRepoError::Internal(_))
    ));
    assert_eq!(
        repo.get(first, "corpus").await.unwrap(),
        Some(original.clone())
    );
    trigger(
        "DROP TRIGGER reject_volume_revision ON volume_revisions",
        "DROP TRIGGER reject_volume_revision",
    )
    .await;
    if let TestDb::Postgres(pool) = &deps.test_db {
        pool.with_rw("volume-test", "trigger")
            .execute(sqlx::query("DROP FUNCTION reject_volume_revision()"))
            .await
            .unwrap();
    }

    config.bucket = "replacement-bucket".to_string();
    config.auth = VolumeAuthPath(AgentSecretPath(vec!["rotatedAwsKeys".into()]));
    let competing = VolumeConfig {
        bucket: "competing-bucket".into(),
        auth: VolumeAuthPath(AgentSecretPath(vec!["competingAwsKeys".into()])),
        ..config.clone()
    };
    let create_first = repo.create(first, "contested", &config, actor);
    let create_second = repo.create(first, "contested", &competing, actor);
    let update_first = repo.update(first, original.id, original.revision, &config, actor);
    let update_second = repo.update(first, original.id, original.revision, &competing, actor);
    let history_sql = "SELECT revision_id, config FROM volume_revisions WHERE volume_id = $1 ORDER BY revision_id";
    let exercise_budget = Duration::from_secs(15);
    let (created, updated) = match &deps.test_db {
        TestDb::Postgres(pool) => {
            let sql = pool.with_rw("volume-test", "gate");
            let mut trigger_sql = pool.with_rw("volume-test", "trigger");
            trigger_sql.execute(sqlx::query("CREATE FUNCTION pause_volume_revision() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_advisory_xact_lock(1619); RETURN NEW; END; $$")).await.unwrap();
            trigger_sql.execute(sqlx::query("CREATE TRIGGER pause_volume_revision BEFORE INSERT ON volume_revisions FOR EACH ROW EXECUTE FUNCTION pause_volume_revision()")).await.unwrap();
            let wait_for_lock = |blocker| async move {
                futures::stream::repeat(()).then(|()| async move {
                        pool.with_ro("volume-test", "observe").fetch_optional_as::<(i32,), _>(sqlx::query_as("SELECT pid FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND $1 = ANY(pg_blocking_pids(pid))").bind(blocker)).await.unwrap()
                    }).filter_map(futures::future::ready).boxed().next().await.unwrap().0
            };
            // Block competing updates while the first update has changed the pointer.
            let mut gate = sql.begin().await.unwrap();
            let lock = "SELECT pg_backend_pid() FROM pg_advisory_xact_lock(1619)";
            let (pid,): (i32,) = gate.fetch_one_as(sqlx::query_as(lock)).await.unwrap();
            let finish_update = async {
                let writer = wait_for_lock(pid).await;
                let observe = async {
                    wait_for_lock(writer).await;
                    assert_eq!(
                        repo.get(first, "corpus").await.unwrap(),
                        Some(original.clone())
                    );
                    gate.commit().await.unwrap();
                };
                tokio::join!(update_second, observe).0
            };
            let updated = tokio::time::timeout(exercise_budget, async {
                tokio::join!(update_first, finish_update)
            })
            .await;
            let race = repo
                .create(first, "retire-race", &original.config, actor)
                .await
                .unwrap();
            let mut gate = sql.begin().await.unwrap();
            let (pid,): (i32,) = gate.fetch_one_as(sqlx::query_as(lock)).await.unwrap();
            let advance = repo.update(first, race.id, race.revision, &config, actor);
            let finish_retire = async {
                let writer = wait_for_lock(pid).await;
                let observe = async {
                    wait_for_lock(writer).await;
                    gate.commit().await.unwrap();
                };
                tokio::join!(repo.delete(first, race.id, race.revision, actor), observe).0
            };
            let retire_race = tokio::time::timeout(exercise_budget, async {
                tokio::join!(advance, finish_retire)
            })
            .await;
            let mut gate = sql.begin().await.unwrap();
            let (pid,): (i32,) = gate.fetch_one_as(sqlx::query_as(lock)).await.unwrap();
            let finish_create = async {
                let writer = wait_for_lock(pid).await;
                let observe = async {
                    wait_for_lock(writer).await;
                    assert!(repo.get(first, "contested").await.unwrap().is_none());
                    gate.commit().await.unwrap();
                };
                tokio::join!(create_second, observe).0
            };
            let created = tokio::time::timeout(exercise_budget, async {
                tokio::join!(create_first, finish_create)
            })
            .await;
            trigger_sql
                .execute(sqlx::query(
                    "DROP TRIGGER pause_volume_revision ON volume_revisions",
                ))
                .await
                .unwrap();
            trigger_sql
                .execute(sqlx::query("DROP FUNCTION pause_volume_revision()"))
                .await
                .unwrap();
            let deletion = repo
                .create(first, "retire-first", &original.config, actor)
                .await
                .unwrap();
            trigger_sql.execute(sqlx::query("CREATE FUNCTION pause_volume_retirement() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_advisory_xact_lock(1619); RETURN NEW; END; $$")).await.unwrap();
            trigger_sql.execute(sqlx::query("CREATE TRIGGER pause_volume_retirement AFTER UPDATE ON volumes FOR EACH ROW WHEN (NEW.name = 'retire-first' AND OLD.deleted_at IS NULL AND NEW.deleted_at IS NOT NULL) EXECUTE FUNCTION pause_volume_retirement()")).await.unwrap();
            let mut gate = sql.begin().await.unwrap();
            let (pid,): (i32,) = gate.fetch_one_as(sqlx::query_as(lock)).await.unwrap();
            let finish_update = async {
                let deleting = wait_for_lock(pid).await;
                let observe = async {
                    wait_for_lock(deleting).await;
                    gate.commit().await.unwrap();
                };
                tokio::join!(
                    repo.update(first, deletion.id, deletion.revision, &competing, actor),
                    observe
                )
                .0
            };
            let retired_first = tokio::time::timeout(exercise_budget, async {
                tokio::join!(
                    repo.delete(first, deletion.id, deletion.revision, actor),
                    finish_update
                )
            })
            .await;
            trigger_sql
                .execute(sqlx::query(
                    "DROP TRIGGER pause_volume_retirement ON volumes",
                ))
                .await
                .unwrap();
            trigger_sql
                .execute(sqlx::query("DROP FUNCTION pause_volume_retirement()"))
                .await
                .unwrap();
            let (retired, advanced) = retired_first.expect("delete/update ordering timed out");
            retired.unwrap();
            assert!(matches!(advanced, Err(VolumeRepoError::RevisionConflict)));
            assert!(repo.get(first, "retire-first").await.unwrap().is_none());
            let history: Vec<(i64, String)> = pool
                .with_ro("volume-test", "retired-history")
                .fetch_all_as(sqlx::query_as(history_sql).bind(deletion.id.0))
                .await
                .unwrap();
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].0, 0);
            assert_eq!(
                serde_json::from_str::<VolumeConfig>(&history[0].1).unwrap(),
                original.config
            );
            let (advanced, retired) = retire_race.expect("update/delete ordering timed out");
            assert!(matches!(retired, Err(VolumeRepoError::RevisionConflict)));
            let advanced = advanced.unwrap();
            assert_eq!(advanced.revision, race.revision.next().unwrap());
            assert_eq!(advanced.config, config);
            assert_eq!(
                repo.get(first, "retire-race").await.unwrap(),
                Some(advanced.clone())
            );
            repo.delete(first, advanced.id, advanced.revision, actor)
                .await
                .unwrap();
            (
                created.expect("create ordering timed out"),
                updated.expect("update ordering timed out"),
            )
        }
        TestDb::Sqlite(pool) => {
            use golem_service_base::db::sqlite::SqlitePool;
            use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

            let (path,): (String,) = pool
                .with_ro("volume-test", "file")
                .fetch_one_as(sqlx::query_as(
                    "SELECT file FROM pragma_database_list WHERE name = 'main'",
                ))
                .await
                .unwrap();
            let options = SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(false);
            let open_writer = || {
                SqlitePoolOptions::new()
                    .max_connections(1)
                    .idle_timeout(None)
                    .max_lifetime(None)
                    .connect_with(options.clone())
            };
            let first_writer = open_writer().await.unwrap();
            let second_writer = open_writer().await.unwrap();
            let winner =
                DbVolumeRepo::new(SqlitePool::new(first_writer.clone(), first_writer.clone()));
            let loser = DbVolumeRepo::new(SqlitePool::new(
                second_writer.clone(),
                second_writer.clone(),
            ));
            let created = sqlite_catalog_order(
                &first_writer,
                &second_writer,
                exercise_budget,
                winner.create(first, "contested", &config, actor),
                loser.create(first, "contested", &competing, actor),
            )
            .await;
            let updated = sqlite_catalog_order(
                &first_writer,
                &second_writer,
                exercise_budget,
                winner.update(first, original.id, original.revision, &config, actor),
                loser.update(first, original.id, original.revision, &competing, actor),
            )
            .await;
            let race = repo
                .create(first, "retire-race", &original.config, actor)
                .await
                .unwrap();
            let (advanced, retired) = sqlite_catalog_order(
                &first_writer,
                &second_writer,
                exercise_budget,
                winner.update(first, race.id, race.revision, &config, actor),
                loser.delete(first, race.id, race.revision, actor),
            )
            .await;
            let advanced = advanced.unwrap();
            assert!(matches!(retired, Err(VolumeRepoError::RevisionConflict)));
            assert_eq!(advanced.revision, race.revision.next().unwrap());
            assert_eq!(advanced.config, config);
            assert_eq!(
                repo.get(first, "retire-race").await.unwrap(),
                Some(advanced.clone())
            );
            repo.delete(first, advanced.id, advanced.revision, actor)
                .await
                .unwrap();
            (created, updated)
        }
    };
    let created = match created {
        (Ok(entry), Err(VolumeRepoError::NameConflict))
        | (Err(VolumeRepoError::NameConflict), Ok(entry)) => entry,
        other => panic!("expected one active name: {other:?}"),
    };
    assert_eq!(
        repo.get(first, "contested").await.unwrap(),
        Some(created.clone())
    );
    repo.delete(first, created.id, created.revision, actor)
        .await
        .unwrap();
    let winning_config = match updated {
        (Ok(_), Err(VolumeRepoError::RevisionConflict)) => &config,
        (Err(VolumeRepoError::RevisionConflict), Ok(_)) => &competing,
        other => panic!("expected one revision advance: {other:?}"),
    };
    // Discard the successful reply and retry the same write.
    let updated = repo.get(first, "corpus").await.unwrap().unwrap();
    assert_eq!(updated.revision, VolumeRevision::INITIAL.next().unwrap());
    assert_eq!(&updated.config, winning_config);

    assert!(matches!(
        repo.update(first, original.id, original.revision, winning_config, actor)
            .await,
        Err(VolumeRepoError::RevisionConflict)
    ));
    assert!(matches!(
        repo.delete(first, original.id, original.revision, actor)
            .await,
        Err(VolumeRepoError::RevisionConflict)
    ));
    let (old_id, old_revision) = (original.id, updated.revision);
    let delayed = async {
        tokio::join!(
            repo.update(first, old_id, old_revision, &original.config, actor),
            repo.delete(first, old_id, old_revision, actor),
        )
    };
    repo.delete(first, original.id, updated.revision, actor)
        .await
        .unwrap();
    assert!(repo.get(first, "corpus").await.unwrap().is_none());
    let recreated = repo.create(first, "corpus", &config, actor).await.unwrap();
    assert_ne!(recreated.id, original.id);
    let (late_update, late_delete) = tokio::time::timeout(exercise_budget, delayed)
        .await
        .unwrap();
    assert!(matches!(
        late_update,
        Err(VolumeRepoError::RevisionConflict)
    ));
    assert!(matches!(
        late_delete,
        Err(VolumeRepoError::RevisionConflict)
    ));
    assert_eq!(repo.list(first).await.unwrap(), vec![recreated]);

    // Check the stored history without adding a catalog history operation.
    let history: Vec<(i64, String)> = match &deps.test_db {
        TestDb::Postgres(pool) => pool
            .with_ro("volume-test", "history")
            .fetch_all_as(sqlx::query_as(history_sql).bind(original.id.0))
            .await
            .unwrap(),
        TestDb::Sqlite(pool) => pool
            .with_ro("volume-test", "history")
            .fetch_all_as(sqlx::query_as(history_sql).bind(original.id.0))
            .await
            .unwrap(),
    };
    assert_eq!(
        history
            .into_iter()
            .map(|(key, config)| (key, serde_json::from_str::<VolumeConfig>(&config).unwrap()))
            .collect::<Vec<_>>(),
        vec![(0, original.config), (1, winning_config.clone())]
    );
}

async fn sqlite_catalog_order<W, L>(
    first: &sqlx::SqlitePool,
    second: &sqlx::SqlitePool,
    budget: std::time::Duration,
    winner: impl Future<Output = W>,
    loser: impl Future<Output = L>,
) -> (W, L) {
    use std::ffi::{c_int, c_void};
    use std::sync::mpsc;
    use tokio::sync::oneshot;

    struct BusyGate {
        waiting: mpsc::Sender<()>,
        committed: mpsc::Receiver<()>,
        budget: std::time::Duration,
    }
    unsafe extern "C" fn wait_for_commit(context: *mut c_void, attempts: c_int) -> c_int {
        // SAFETY: The fixture keeps this context alive until it unregisters the callback.
        let gate = unsafe { &*context.cast::<BusyGate>() };
        c_int::from(
            attempts == 0
                && gate.waiting.send(()).is_ok()
                && gate.committed.recv_timeout(gate.budget).is_ok(),
        )
    }

    let (at_commit, reached_commit) = oneshot::channel();
    let (waiting, reached_lock) = mpsc::channel();
    let (finished, committed) = mpsc::channel();
    let gate = Box::leak(Box::new(BusyGate {
        waiting,
        committed,
        budget,
    }));
    let mut second_conn = second.acquire().await.unwrap();
    {
        let mut handle = second_conn.lock_handle().await.unwrap();
        // SAFETY: SQLx locks the connection while the fixture sets its native busy handler.
        let code = unsafe {
            libsqlite3_sys::sqlite3_busy_handler(
                handle.as_raw_handle().as_ptr(),
                Some(wait_for_commit),
                std::ptr::from_mut(gate).cast(),
            )
        };
        assert_eq!(code, libsqlite3_sys::SQLITE_OK);
    }
    drop(second_conn);
    let mut first_conn = first.acquire().await.unwrap();
    let mut at_commit = Some(at_commit);
    let mut first_handle = first_conn.lock_handle().await.unwrap();
    first_handle.set_commit_hook(move || {
        at_commit.take().is_some_and(|signal| {
            signal.send(()).is_ok() && reached_lock.recv_timeout(budget).is_ok()
        })
    });
    drop(first_handle);
    drop(first_conn);

    let ordered = tokio::time::timeout(budget, async {
        tokio::join!(
            async {
                let result = winner.await;
                let _ = finished.send(());
                result
            },
            async {
                match reached_commit.await {
                    Ok(()) => Some(loser.await),
                    Err(_) => None,
                }
            }
        )
    })
    .await;
    first
        .acquire()
        .await
        .unwrap()
        .lock_handle()
        .await
        .unwrap()
        .remove_commit_hook();
    let mut second_conn = second.acquire().await.unwrap();
    let mut handle = second_conn.lock_handle().await.unwrap();
    // SAFETY: Both operations have settled. Remove SQLite's reference before freeing the context.
    unsafe {
        assert_eq!(
            libsqlite3_sys::sqlite3_busy_timeout(handle.as_raw_handle().as_ptr(), 5000),
            libsqlite3_sys::SQLITE_OK
        );
        drop(Box::from_raw(std::ptr::from_mut(gate)));
    }
    let (winner, loser) = ordered.expect("SQLite catalog ordering timed out");
    (
        winner,
        loser.expect("SQLite winner did not reach its commit hook"),
    )
}

pub async fn test_retry_policy_and_agent_secret_natural_key_lookups(deps: &Deps) {
    use golem_common::model::retry_policy::{RetryPolicyId, RetryPolicyRevision};
    use golem_registry_service::repo::model::retry_policy::{
        RetryPolicyCreationRecord, RetryPolicyRepoError,
    };

    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let environment_id = EnvironmentId(env.revision.environment_id);
    let actor = AccountId(owner.revision.account_id);

    let retry_id = RetryPolicyId::new();
    let retry = RetryPolicyCreationRecord::new(
        retry_id,
        environment_id,
        "retry.with.dots".to_string(),
        10,
        "true".to_string(),
        "{}".to_string(),
        actor,
    );
    let _ = deps.retry_policy_repo.create(retry.clone()).await.unwrap();
    let found = deps
        .retry_policy_repo
        .get_for_environment_and_name(environment_id.0, &retry.name)
        .await
        .unwrap()
        .unwrap();
    check!(found.revision.retry_policy_id == retry_id.0);
    check!(
        deps.retry_policy_repo
            .get_for_environment_and_name(environment_id.0, "missing")
            .await
            .unwrap()
            .is_none()
    );
    check!(matches!(
        deps.retry_policy_repo.create(retry.clone()).await,
        Err(RetryPolicyRepoError::NameViolatesUniqueness)
    ));
    let mut deleted_retry = retry.revision;
    deleted_retry.revision_id = RetryPolicyRevision::INITIAL.next().unwrap().into();
    deleted_retry.audit = DeletableRevisionAuditFields::deletion(actor.0);
    let _ = deps.retry_policy_repo.delete(deleted_retry).await.unwrap();
    check!(
        deps.retry_policy_repo
            .get_for_environment_and_name(environment_id.0, &retry.name)
            .await
            .unwrap()
            .is_none()
    );

    for path in [
        vec!["single".to_string()],
        vec!["segment.with.dots".to_string()],
        vec![
            "multi".to_string(),
            "segment".to_string(),
            "path".to_string(),
        ],
    ] {
        let secret_id = AgentSecretId::new();
        let creation = AgentSecretCreationRecord::new(
            secret_id,
            environment_id,
            AgentSecretOwner::Environment,
            CanonicalAgentSecretPath(path.clone()),
            SchemaGraph::empty(),
            None,
            vec![],
            actor,
        );
        let _ = deps
            .agent_secret_repo
            .create(creation.clone())
            .await
            .unwrap();
        let found = deps
            .agent_secret_repo
            .get_for_environment_and_path(environment_id.0, path.clone())
            .await
            .unwrap()
            .unwrap();
        check!(found.revision.agent_secret_id == secret_id.0);
        check!(matches!(
            deps.agent_secret_repo.create(creation).await,
            Err(golem_registry_service::repo::model::agent_secrets::AgentSecretRepoError::SecretViolatesUniqueness)
        ));
    }

    let deleted_path = vec!["deleted".to_string(), "secret".to_string()];
    let deleted_id = AgentSecretId::new();
    let _ = deps
        .agent_secret_repo
        .create(AgentSecretCreationRecord::new(
            deleted_id,
            environment_id,
            AgentSecretOwner::Environment,
            CanonicalAgentSecretPath(deleted_path.clone()),
            SchemaGraph::empty(),
            None,
            vec![],
            actor,
        ))
        .await
        .unwrap();
    let _ = deps
        .agent_secret_repo
        .delete(
            AgentSecretRevisionRecord::delete(deleted_id, AgentSecretRevision::INITIAL, actor)
                .unwrap(),
        )
        .await
        .unwrap();
    check!(
        deps.agent_secret_repo
            .get_for_environment_and_path(environment_id.0, deleted_path)
            .await
            .unwrap()
            .is_none()
    );
    check!(
        deps.agent_secret_repo
            .get_for_environment_and_path(environment_id.0, vec!["missing".to_string()])
            .await
            .unwrap()
            .is_none()
    );
}

pub async fn test_environment_create_concurrently(deps: &Deps) {
    let user = deps.create_account().await;
    let app = deps.create_application(user.revision.account_id).await;
    let concurrency = 20;

    let results = join_all(
        (0..concurrency)
            .map(|_| async move {
                let revision = EnvironmentRevisionRecord {
                    environment_id: new_repo_uuid(),
                    revision_id: 0,
                    name: "local".to_string(),
                    audit: DeletableRevisionAuditFields::new(user.revision.account_id),
                    compatibility_check: false,
                    tool_compatibility_mode: "structural-subtype".to_string(),
                    version_check: false,
                    security_overrides: false,
                    hash: SqlBlake3Hash::empty(),
                };
                deps.environment_repo
                    .create(
                        app.revision.application_id,
                        revision.clone(),
                        test_environment_default_card_record(revision.environment_id),
                    )
                    .await
            })
            .collect::<Vec<_>>(),
    )
    .await;

    assert_eq!(results.len(), concurrency);
    let created = results.iter().filter(|result| result.is_ok()).count();
    let skipped = results
        .iter()
        .filter(|result| {
            matches!(
                result,
                Err(EnvironmentRepoError::EnvironmentViolatesUniqueness)
            )
        })
        .count();
    check!(created == 1);
    check!(skipped == concurrency - 1);
}

pub async fn test_environment_update(deps: &Deps) {
    let user = deps.create_account().await;
    let app = deps.create_application(user.revision.account_id).await;
    let env_rev_0 = deps.create_env(app.revision.application_id).await;

    let env_rev_1 = EnvironmentRevisionRecord {
        environment_id: env_rev_0.revision.environment_id,
        revision_id: 1,
        name: env_rev_0.revision.name.clone(),
        audit: DeletableRevisionAuditFields::new(user.revision.account_id),
        compatibility_check: true,
        tool_compatibility_mode: "structural-subtype".to_string(),
        version_check: true,
        security_overrides: false,
        hash: SqlBlake3Hash::empty(),
    }
    .with_updated_hash()
    .unwrap();

    let revision_1_created = deps
        .environment_repo
        .update(env_rev_1.clone())
        .await
        .unwrap();

    assert!(env_rev_1 == revision_1_created.revision);
    assert!(env_rev_0.revision.name == revision_1_created.revision.name);
    assert!(env_rev_0.application_id == revision_1_created.application_id);

    let revision_1_retry = deps.environment_repo.update(env_rev_1.clone()).await;

    assert!(let Err(EnvironmentRepoError::ConcurrentModification) = revision_1_retry);

    let rev_1_by_name = deps
        .environment_repo
        .get_by_name(env_rev_0.application_id, &env_rev_0.revision.name)
        .await
        .unwrap();
    let_assert!(Some(rev_1_by_name) = rev_1_by_name);
    assert!(env_rev_1 == rev_1_by_name.revision);
    assert!(env_rev_0.revision.name == rev_1_by_name.revision.name);
    assert!(env_rev_0.application_id == rev_1_by_name.application_id);

    let rev_1_by_id = deps
        .environment_repo
        .get_by_id(env_rev_1.environment_id, false)
        .await
        .unwrap();
    let_assert!(Some(rev_1_by_id) = rev_1_by_id);
    assert!(env_rev_1 == rev_1_by_id.revision);
    assert!(env_rev_0.revision.name == rev_1_by_id.revision.name);
    assert!(env_rev_0.application_id == rev_1_by_id.application_id);

    let env_rev_2 = EnvironmentRevisionRecord {
        environment_id: env_rev_0.revision.environment_id,
        revision_id: 2,
        name: env_rev_1.name.clone(),
        audit: DeletableRevisionAuditFields::new(user.revision.account_id),
        compatibility_check: true,
        tool_compatibility_mode: "structural-subtype".to_string(),
        version_check: true,
        security_overrides: false,
        hash: SqlBlake3Hash::empty(),
    }
    .with_updated_hash()
    .unwrap();

    let revision_2_created = deps
        .environment_repo
        .update(env_rev_2.clone())
        .await
        .unwrap();

    assert!(env_rev_2 == revision_2_created.revision);
    assert!(env_rev_0.revision.name == revision_2_created.revision.name);
    assert!(env_rev_0.application_id == revision_2_created.application_id);

    let revision_1_retry = deps.environment_repo.update(env_rev_1.clone()).await;
    assert!(let Err(EnvironmentRepoError::ConcurrentModification) = revision_1_retry);

    let revision_2_retry = deps.environment_repo.update(env_rev_2.clone()).await;
    assert!(let Err(EnvironmentRepoError::ConcurrentModification) = revision_2_retry);

    let rev_2_by_name = deps
        .environment_repo
        .get_by_name(env_rev_0.application_id, &env_rev_0.revision.name)
        .await
        .unwrap();
    let_assert!(Some(rev_2_by_name) = rev_2_by_name);
    assert!(env_rev_2 == rev_2_by_name.revision);
    assert!(env_rev_0.revision.name == rev_2_by_name.revision.name);
    assert!(env_rev_0.application_id == rev_2_by_name.application_id);

    let rev_2_by_id = deps
        .environment_repo
        .get_by_id(env_rev_2.environment_id, false)
        .await
        .unwrap();
    let_assert!(Some(rev_2_by_id) = rev_2_by_id);
    assert!(env_rev_2 == rev_2_by_id.revision);
    assert!(env_rev_0.revision.name == rev_2_by_id.revision.name);
    assert!(env_rev_0.application_id == rev_2_by_id.application_id);
}

pub async fn test_environment_update_concurrently(deps: &Deps) {
    let user = deps.create_account().await;
    let app = deps.create_application(user.revision.account_id).await;
    let env_rev_0 = deps.create_env(app.revision.application_id).await;
    let concurrency = 20;

    let results = join_all(
        (0..concurrency)
            .map(|_| async {
                let revision = EnvironmentRevisionRecord {
                    environment_id: env_rev_0.revision.environment_id,
                    revision_id: 1,
                    name: env_rev_0.revision.name.clone(),
                    audit: DeletableRevisionAuditFields::new(user.revision.account_id),
                    compatibility_check: false,
                    tool_compatibility_mode: "structural-subtype".to_string(),
                    version_check: false,
                    security_overrides: false,
                    hash: SqlBlake3Hash::empty(),
                };
                deps.environment_repo.update(revision.clone()).await
            })
            .collect::<Vec<_>>(),
    )
    .await;

    let created_count = results.iter().filter(|result| result.is_ok()).count();
    let skipped_count = results
        .iter()
        .filter(|result| matches!(result, Err(EnvironmentRepoError::ConcurrentModification)))
        .count();

    check!(created_count == 1);
    check!(skipped_count == concurrency - 1);
}

pub async fn test_environment_default_card_ids_by_account_excludes_deleted(deps: &Deps) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;

    let refs = deps
        .environment_repo
        .list_default_card_refs_by_account(owner.revision.account_id)
        .await
        .unwrap();
    assert_eq!(refs.len(), 1);

    let _ = deps
        .environment_repo
        .delete(EnvironmentRevisionRecord {
            revision_id: env.revision.revision_id + 1,
            ..env.revision.clone()
        })
        .await
        .unwrap();

    let refs = deps
        .environment_repo
        .list_default_card_refs_by_account(owner.revision.account_id)
        .await
        .unwrap();
    assert!(refs.is_empty());
}

pub async fn test_deleted_environment_default_card_revoke_returns_not_found(deps: &Deps) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let services = environment_service_deps(deps);

    let env = services
        .environment_service
        .create(
            ApplicationId(app.revision.application_id),
            EnvironmentCreation {
                name: EnvironmentName("env".to_string()),
                compatibility_check: false,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let refs = deps
        .environment_repo
        .list_default_card_refs_by_account(owner.revision.account_id)
        .await
        .unwrap();
    assert_eq!(refs.len(), 1);
    let default_card_id = refs[0].card_id;

    services
        .environment_service
        .delete(env.id, env.revision, &AuthCtx::System)
        .await
        .unwrap();

    let get_error = services
        .card_service
        .get_card(default_card_id, &AuthCtx::System)
        .await
        .unwrap_err();
    assert!(matches!(get_error, CardError::CardNotFound(card_id) if card_id == default_card_id));

    let revoke_error = services
        .card_service
        .revoke_card(default_card_id, &AuthCtx::System)
        .await
        .unwrap_err();
    match revoke_error {
        CardError::CardNotFound(card_id) if card_id == default_card_id => {}
        other => panic!(
            "deleted environment default cards should not remain revokable through the raw card row; expected CardNotFound({default_card_id}), got {other:?}"
        ),
    }
}

pub async fn test_environment_default_card_ref_names_its_owner_account(deps: &Deps) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let services = environment_service_deps(deps);

    let env = services
        .environment_service
        .create(
            ApplicationId(app.revision.application_id),
            EnvironmentCreation {
                name: EnvironmentName("env".to_string()),
                compatibility_check: false,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let by_environment = deps
        .environment_repo
        .get_default_card_ref_by_environment(env.id.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        by_environment.account_id,
        AccountId(owner.revision.account_id)
    );

    let by_account = deps
        .environment_repo
        .list_default_card_refs_by_account(owner.revision.account_id)
        .await
        .unwrap();
    assert_eq!(by_account.len(), 1);
    assert_eq!(
        by_account[0].account_id,
        AccountId(owner.revision.account_id)
    );
}

pub async fn test_deleted_environment_default_card_is_not_reported_existing(deps: &Deps) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let services = environment_service_deps(deps);

    let env = services
        .environment_service
        .create(
            ApplicationId(app.revision.application_id),
            EnvironmentCreation {
                name: EnvironmentName("env".to_string()),
                compatibility_check: false,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let refs = deps
        .environment_repo
        .list_default_card_refs_by_account(owner.revision.account_id)
        .await
        .unwrap();
    assert_eq!(refs.len(), 1);
    let default_card_id = refs[0].card_id;

    services
        .environment_service
        .delete(env.id, env.revision, &AuthCtx::System)
        .await
        .unwrap();

    let get_error = services
        .card_service
        .get_card(default_card_id, &AuthCtx::System)
        .await
        .unwrap_err();
    assert!(matches!(get_error, CardError::CardNotFound(card_id) if card_id == default_card_id));

    assert!(
        services
            .card_service
            .get_cards(vec![default_card_id])
            .await
            .unwrap()
            .is_empty()
    );

    let existing = services
        .card_service
        .existing(vec![default_card_id])
        .await
        .unwrap();

    assert!(
        existing.is_empty(),
        "deleted environment-default cards are logically not found and must not be reported as existing"
    );
}

pub async fn test_runtime_descendants_of_deleted_environment_default_card_are_not_live(
    deps: &Deps,
) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let services = environment_service_deps(deps);

    let env = services
        .environment_service
        .create(
            ApplicationId(app.revision.application_id),
            EnvironmentCreation {
                name: EnvironmentName("env".to_string()),
                compatibility_check: false,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let refs = deps
        .environment_repo
        .list_default_card_refs_by_account(owner.revision.account_id)
        .await
        .unwrap();
    assert_eq!(refs.len(), 1);
    let default_card_id = refs[0].card_id;

    let child_id = CardId::new();
    let mut provenance = runtime_card_provenance();
    provenance.environment_id = env.id;
    services
        .card_service
        .create_runtime_card(
            runtime_card(child_id, vec![default_card_id]),
            provenance.clone(),
            &AuthCtx::System,
        )
        .await
        .unwrap();

    services
        .environment_service
        .delete(env.id, env.revision, &AuthCtx::System)
        .await
        .unwrap();

    assert!(
        services
            .card_service
            .existing(vec![default_card_id, child_id])
            .await
            .unwrap()
            .is_empty(),
        "revoking a parent must also make its runtime descendants non-live"
    );

    let grandchild_id = CardId::new();
    let error = services
        .card_service
        .create_runtime_card(
            runtime_card(grandchild_id, vec![child_id]),
            provenance,
            &AuthCtx::System,
        )
        .await
        .unwrap_err();
    assert!(matches!(error, CardError::CardNotFound(card_id) if card_id == child_id));
}

pub async fn test_environment_deletion_revokes_component_card_runtime_descendants(deps: &Deps) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let services = environment_service_deps(deps);
    let env = services
        .environment_service
        .create(
            ApplicationId(app.revision.application_id),
            EnvironmentCreation {
                name: EnvironmentName("env-with-component-card".to_string()),
                compatibility_check: false,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let component_id = ComponentId(new_repo_uuid());
    let agent_type = AgentTypeName("agent".to_string());
    let initial_card = PolymorphicCard {
        card_id: CardId(new_repo_uuid()),
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: Timestamp::now(),
        expires_at: None,
        system_card: false,
    };
    let metadata = ComponentMetadata::from_parts(
        KnownExports::default(),
        vec![],
        vec![],
        BTreeMap::from([(
            agent_type.clone(),
            AgentTypeProvisionConfig {
                initial_permissions: initial_card.clone(),
                env: BTreeMap::new(),
                config: Default::default(),
                plugins: Vec::new(),
                files: Vec::new(),
            },
        )]),
    );
    deps.component_repo
        .create(
            env.id.0,
            "component",
            ComponentRevisionRecord {
                component_id: component_id.0,
                revision_id: ComponentRevision::INITIAL.into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
                size: 0.into(),
                metadata: Blob::new(metadata),
                object_store_key: "component".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            vec![CardRecord::polymorphic_creation(
                initial_card.clone(),
                Some(CardManagedBy::AgentInitial(CardManagedByAgentInitial {
                    component_id,
                    component_revision: ComponentRevision::INITIAL,
                    agent_type,
                })),
            )],
        )
        .await
        .unwrap();

    let child_id = CardId::new();
    let mut provenance = runtime_card_provenance();
    provenance.environment_id = env.id;
    services
        .card_service
        .create_runtime_card(
            runtime_card(child_id, vec![initial_card.card_id]),
            provenance.clone(),
            &AuthCtx::System,
        )
        .await
        .unwrap();

    services
        .environment_service
        .delete(env.id, env.revision, &AuthCtx::System)
        .await
        .unwrap();

    let grandchild_id = CardId::new();
    let creation = services
        .card_service
        .create_runtime_card(
            runtime_card(grandchild_id, vec![child_id]),
            provenance,
            &AuthCtx::System,
        )
        .await;
    let existing = services
        .card_service
        .existing(vec![initial_card.card_id, child_id, grandchild_id])
        .await
        .unwrap();

    assert!(
        matches!(creation, Err(CardError::CardNotFound(card_id)) if card_id == child_id)
            && existing.is_empty(),
        "environment deletion must revoke component cards and their runtime descendants; creation result: {creation:?}, existing cards: {existing:?}"
    );
}

pub async fn test_environment_default_card_tracks_environment_rename(deps: &Deps) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let services = environment_service_deps(deps);

    let env = services
        .environment_service
        .create(
            ApplicationId(app.revision.application_id),
            EnvironmentCreation {
                name: EnvironmentName("old-env".to_string()),
                compatibility_check: false,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();

    services
        .environment_service
        .update(
            env.id,
            EnvironmentUpdate {
                current_revision: env.revision,
                name: Some(EnvironmentName("new-env".to_string())),
                compatibility_check: None,
                tool_compatibility_mode: None,
                version_check: None,
                security_overrides: None,
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let refs = deps
        .environment_repo
        .list_default_card_refs_by_account(owner.revision.account_id)
        .await
        .unwrap();
    assert_eq!(refs.len(), 1);

    let card = services
        .card_service
        .get_card(refs[0].card_id, &AuthCtx::System)
        .await
        .unwrap();

    assert!(
        default_card_contains_current_environment_permissions(
            &card,
            &EnvironmentName("new-env".to_string())
        ),
        "environment default card should grant permissions for the current environment name after rename"
    );
}

pub async fn test_environment_default_card_tracks_application_rename(deps: &Deps) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let services = environment_service_deps(deps);

    let env = services
        .environment_service
        .create(
            ApplicationId(app.revision.application_id),
            EnvironmentCreation {
                name: EnvironmentName("env".to_string()),
                compatibility_check: false,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();

    deps.application_repo
        .update(ApplicationRevisionRecord {
            application_id: app.revision.application_id,
            revision_id: app.revision.revision_id + 1,
            name: "new-app".to_string(),
            audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
        })
        .await
        .unwrap();

    let refs = deps
        .environment_repo
        .list_default_card_refs_by_account(owner.revision.account_id)
        .await
        .unwrap();
    assert_eq!(refs.len(), 1);

    let card = services
        .card_service
        .get_card(refs[0].card_id, &AuthCtx::System)
        .await
        .unwrap();

    assert!(
        default_card_contains_current_application_permissions(
            &card,
            &ApplicationName("new-app".to_string()),
            &env.name,
        ),
        "environment default card should grant permissions for the current application name after rename"
    );
}

struct EnvironmentServiceDeps {
    environment_service: Arc<EnvironmentService>,
    component_service: Arc<ComponentService>,
    card_service: CardService,
}

fn environment_service_deps(deps: &Deps) -> EnvironmentServiceDeps {
    environment_service_deps_with_card_decisions(deps, None)
}

/// The services of `environment_service_deps`, with `card_decisions` as the card service's
/// decision step when it is given.
fn environment_service_deps_with_card_decisions(
    deps: &Deps,
    card_decisions: Option<golem_registry_service::services::decision::Decisions>,
) -> EnvironmentServiceDeps {
    match &deps.test_db {
        TestDb::Postgres(pool) => {
            let notifier = deps.test_registry_change_notifier();
            let plan_service = Arc::new(PlanService::new(Arc::new(DbPlanRepo::new(pool.clone()))));
            let account_service = Arc::new(AccountService::new(
                Arc::new(DbAccountRepo::new(pool.clone())),
                plan_service,
                golem_common::model::plan::PlanId(deps.test_plan_id()),
                notifier.clone(),
                crate::repo::test_decisions(pool.clone()),
            ));
            let account_usage_service = Arc::new(AccountUsageService::new(
                Arc::new(DbAccountUsageRepo::new(pool.clone())),
                account_service.clone(),
                Arc::new(DbEnvironmentRepo::new(pool.clone())),
                Arc::new(InMemoryBlobStorage::new()),
                false,
                golem_registry_service::services::account_usage::BLOB_STORAGE_RECONCILIATION_INTERVAL,
            ));
            let application_service = Arc::new(ApplicationService::new(
                Arc::new(DbApplicationRepo::new(pool.clone())),
                account_service.clone(),
                account_usage_service.clone(),
                notifier.clone(),
                crate::repo::test_decisions(pool.clone()),
            ));
            let environment_service = EnvironmentService::new(
                Arc::new(DbEnvironmentRepo::new(pool.clone())),
                application_service.clone(),
                account_usage_service,
                Arc::new(DbPluginRepo::new(pool.clone())),
                AccountId::SYSTEM,
                notifier.clone(),
                crate::repo::test_decisions(pool.clone()),
            );
            let environment_service = Arc::new(environment_service);
            let permission_share_service = Arc::new(PermissionShareService::new(
                Arc::new(DbPermissionShareRepo::new(pool.clone())),
                account_service.clone(),
                notifier.clone(),
            ));
            let deployment_service = Arc::new(DeploymentService::new(
                environment_service.clone(),
                application_service,
                Arc::new(DbDeploymentRepo::new(pool.clone())),
                Arc::new(
                    golem_registry_service::services::native_tool_catalog::NativeToolCatalog::default(),
                ),
            ));
            let component_service = Arc::new(ComponentService::new(
                Arc::new(DbComponentRepo::new(pool.clone())),
                Arc::new(ComponentObjectStore::new(Arc::new(
                    InMemoryBlobStorage::new(),
                ))),
                environment_service.clone(),
                deployment_service,
            ));
            let card_service = CardService::new(
                Arc::new(DbCardRepo::new(pool.clone())),
                account_service,
                permission_share_service,
                component_service.clone(),
                environment_service.clone(),
                notifier,
                card_decisions.unwrap_or_else(|| crate::repo::test_decisions(pool.clone())),
            );

            EnvironmentServiceDeps {
                environment_service,
                component_service,
                card_service,
            }
        }
        TestDb::Sqlite(pool) => {
            let notifier = deps.test_registry_change_notifier();
            let plan_service = Arc::new(PlanService::new(Arc::new(DbPlanRepo::new(pool.clone()))));
            let account_service = Arc::new(AccountService::new(
                Arc::new(DbAccountRepo::new(pool.clone())),
                plan_service,
                golem_common::model::plan::PlanId(deps.test_plan_id()),
                notifier.clone(),
                crate::repo::test_decisions(pool.clone()),
            ));
            let account_usage_service = Arc::new(AccountUsageService::new(
                Arc::new(DbAccountUsageRepo::new(pool.clone())),
                account_service.clone(),
                Arc::new(DbEnvironmentRepo::new(pool.clone())),
                Arc::new(InMemoryBlobStorage::new()),
                false,
                golem_registry_service::services::account_usage::BLOB_STORAGE_RECONCILIATION_INTERVAL,
            ));
            let application_service = Arc::new(ApplicationService::new(
                Arc::new(DbApplicationRepo::new(pool.clone())),
                account_service.clone(),
                account_usage_service.clone(),
                notifier.clone(),
                crate::repo::test_decisions(pool.clone()),
            ));
            let environment_service = EnvironmentService::new(
                Arc::new(DbEnvironmentRepo::new(pool.clone())),
                application_service.clone(),
                account_usage_service,
                Arc::new(DbPluginRepo::new(pool.clone())),
                AccountId::SYSTEM,
                notifier.clone(),
                crate::repo::test_decisions(pool.clone()),
            );
            let environment_service = Arc::new(environment_service);
            let permission_share_service = Arc::new(PermissionShareService::new(
                Arc::new(DbPermissionShareRepo::new(pool.clone())),
                account_service.clone(),
                notifier.clone(),
            ));
            let deployment_service = Arc::new(DeploymentService::new(
                environment_service.clone(),
                application_service,
                Arc::new(DbDeploymentRepo::new(pool.clone())),
                Arc::new(
                    golem_registry_service::services::native_tool_catalog::NativeToolCatalog::default(),
                ),
            ));
            let component_service = Arc::new(ComponentService::new(
                Arc::new(DbComponentRepo::new(pool.clone())),
                Arc::new(ComponentObjectStore::new(Arc::new(
                    InMemoryBlobStorage::new(),
                ))),
                environment_service.clone(),
                deployment_service,
            ));
            let card_service = CardService::new(
                Arc::new(DbCardRepo::new(pool.clone())),
                account_service,
                permission_share_service,
                component_service.clone(),
                environment_service.clone(),
                notifier,
                card_decisions.unwrap_or_else(|| crate::repo::test_decisions(pool.clone())),
            );

            EnvironmentServiceDeps {
                environment_service,
                component_service,
                card_service,
            }
        }
    }
}

fn default_card_contains_current_environment_permissions(
    card: &StoredCard,
    environment_name: &EnvironmentName,
) -> bool {
    let StoredCard::Concrete(card) = card else {
        return false;
    };

    let has_environment_permissions = card.lower_positive.iter().any(|permission| {
        matches!(
            permission,
            PermissionPattern::Environment(pattern)
                if matches!(
                    &pattern.owner,
                    EnvironmentOwnerPattern::Environment { environment, .. }
                        if environment == environment_name
                )
        )
    });
    let has_component_permissions = card.lower_positive.iter().any(|permission| {
        matches!(
            permission,
            PermissionPattern::Component(pattern)
                if matches!(
                    &pattern.owner,
                    ComponentOwnerPattern::EnvironmentComponents { environment, .. }
                        if environment == environment_name
                )
        )
    });

    has_environment_permissions && has_component_permissions
}

fn default_card_contains_current_application_permissions(
    card: &StoredCard,
    application_name: &ApplicationName,
    environment_name: &EnvironmentName,
) -> bool {
    let StoredCard::Concrete(card) = card else {
        return false;
    };

    let has_environment_permissions = card.lower_positive.iter().any(|permission| {
        matches!(
            permission,
            PermissionPattern::Environment(pattern)
                if matches!(
                    &pattern.owner,
                    EnvironmentOwnerPattern::Environment { application, environment, .. }
                        if application == application_name && environment == environment_name
                )
        )
    });
    let has_component_permissions = card.lower_positive.iter().any(|permission| {
        matches!(
            permission,
            PermissionPattern::Component(pattern)
                if matches!(
                    &pattern.owner,
                    ComponentOwnerPattern::EnvironmentComponents { application, environment, .. }
                        if application == application_name && environment == environment_name
                )
        )
    });

    has_environment_permissions && has_component_permissions
}

pub async fn test_component_upload_reference_lifetime(deps: &Deps) {
    let user = deps.create_account().await;
    let account = user.revision.account_id;
    let app = deps.create_application(account).await;
    let first = deps.create_env(app.revision.application_id).await;
    let second = deps.create_env(app.revision.application_id).await;
    let repo = deps.component_repo.as_ref();
    let store = ComponentObjectStore::new(deps.blob_storage.clone());
    let bytes: &[u8] = b"same content";
    let (hash, primary_upload) = store
        .stage(repo, AccountId(account), bytes.into())
        .await
        .unwrap();
    let (_, duplicate_upload) = store
        .stage(repo, AccountId(account), bytes.into())
        .await
        .unwrap();
    let primary = primary_upload.object_key.clone();
    let duplicate = duplicate_upload.object_key.clone();
    for (environment_id, upload) in [
        (first.revision.environment_id, primary_upload),
        (second.revision.environment_id, duplicate_upload),
    ] {
        let revision = repo
            .create_with_upload(
                environment_id,
                "dedup",
                ComponentRevisionRecord::creation(
                    ComponentId(new_repo_uuid()),
                    bytes.len() as u64,
                    ComponentMetadata::default(),
                    hash,
                    None,
                    upload.object_key.clone(),
                    AccountId(account),
                ),
                vec![],
                Some(upload),
            )
            .await
            .unwrap();
        assert_eq!(revision.revision.object_store_key, primary);
        assert_eq!(
            store.get(AccountId(account), &primary).await.unwrap(),
            bytes
        );
        if environment_id == first.revision.environment_id {
            deps.blob_storage
                .delete(
                    "test",
                    "simulate_lost_upload",
                    BlobStorageNamespace::ComponentUploads {
                        account_id: AccountId(account),
                    },
                    &PathBuf::from(&primary),
                )
                .await
                .unwrap();
            assert!(store.get(AccountId(account), &primary).await.is_err());
        }
    }

    let primary_row = (account, primary);
    let duplicate_row = (account, duplicate);
    let (_, candidates) = repo.collect_uploads(SqlDateTime::now(), "").await.unwrap();
    assert!(!candidates.contains(&primary_row));
    assert!(candidates.contains(&duplicate_row));
    repo.confirm_upload_deleted(&duplicate_row.1).await.unwrap();

    for (env, eligible) in [(first, false), (second, true)] {
        let _ = deps
            .environment_repo
            .delete(EnvironmentRevisionRecord {
                revision_id: env.revision.revision_id + 1,
                audit: DeletableRevisionAuditFields::deletion(account),
                ..env.revision
            })
            .await
            .unwrap();
        let (_, candidates) = repo.collect_uploads(SqlDateTime::now(), "").await.unwrap();
        assert_eq!(candidates.contains(&primary_row), eligible);
    }
    repo.confirm_upload_deleted(&primary_row.1).await.unwrap();
    assert!(
        !repo
            .collect_uploads(SqlDateTime::now(), "")
            .await
            .unwrap()
            .1
            .contains(&primary_row)
    );
}

pub async fn test_component_executable_revision(deps: &Deps) {
    use golem_common::model::component::{AgentTypeInitialPermissions, ComponentPackageMetadata};
    use sqlx::types::Json;

    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let binary_hash = SqlBlake3Hash::new(blake3::hash(b"executable"));
    let other_binary_hash = SqlBlake3Hash::new(blake3::hash(b"other-executable"));
    let package = ComponentPackageMetadata {
        source: "registry.example/tools/search:1.0.0".into(),
        package_digest: "sha256:package".into(),
        layer_digest: "sha256:layer".into(),
        tool_guest_names: BTreeMap::from([(
            "search".try_into().unwrap(),
            "guest-search".try_into().unwrap(),
        )]),
    };
    let declaration = ToolDeploymentMetadata {
        definition: make_test_tool("search", "1.0.0"),
        configuration: ToolDeclarationConfig {
            tools: Default::default(),
            provision: ToolProvisionConfig::default(),
            binding: ToolBindingInput::default(),
            initial_permissions: Default::default(),
        },
        components: BTreeSet::new(),
        agents: BTreeSet::new(),
    };
    let mut changed_declaration = declaration.clone();
    changed_declaration.configuration.provision.config =
        NormalizedJsonValue::new(serde_json::json!({"region": "west"}));
    changed_declaration.configuration.binding.parameters =
        NormalizedJsonValue::new(serde_json::json!({"limit": 17}));
    changed_declaration.configuration.initial_permissions =
        AgentTypeInitialPermissions::from_patterns(
            vec![
                golem_common::model::card::parse_polymorphic_permission(
                    "filesystem(?agent) @ * : read : /docs/**",
                )
                .unwrap(),
            ],
            vec![],
            vec![],
            vec![],
        );
    changed_declaration
        .components
        .insert(golem_common::model::component::ComponentName(
            "caller".into(),
        ));
    changed_declaration
        .agents
        .insert(AgentTypeName("SearchAgent".into()));
    let metadata = |declaration| {
        ComponentMetadata::from_parts_with_tools(
            KnownExports::default(),
            vec![],
            vec![],
            BTreeMap::new(),
            BTreeMap::from([("search-alias".try_into().unwrap(), declaration)]),
        )
    };
    let original_metadata = metadata(declaration);
    let changed_metadata = metadata(changed_declaration);
    let revision = ComponentRevisionRecord {
        component_id: new_repo_uuid(),
        revision_id: 0,
        hash: SqlBlake3Hash::empty(),
        audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
        size: 10.into(),
        metadata: Blob::new(original_metadata.clone()),
        object_store_key: "executable-revision".into(),
        binary_hash: other_binary_hash,
        package_metadata: Some(Json(package.clone())),
    };
    deps.component_repo
        .create(
            env.revision.environment_id,
            "executable-revision",
            revision.clone(),
            vec![],
        )
        .await
        .unwrap();
    let other = deps
        .component_repo
        .create(
            env.revision.environment_id,
            "other-executable-revision",
            ComponentRevisionRecord {
                component_id: new_repo_uuid(),
                binary_hash,
                ..revision.clone()
            },
            vec![],
        )
        .await
        .unwrap();

    let mut changed_mapping = package.clone();
    changed_mapping.tool_guest_names.insert(
        "search".try_into().unwrap(),
        "renamed-guest".try_into().unwrap(),
    );
    let mut changed_source = package.clone();
    changed_source.source = "registry.example/tools/search:2.0.0".into();
    let mut changed_package_digest = package.clone();
    changed_package_digest.package_digest = "sha256:other-package".into();
    let mut changed_layer_digest = package.clone();
    changed_layer_digest.layer_digest = "sha256:other-layer".into();
    let variants = [
        (None, original_metadata.clone(), 1),
        (Some(package.clone()), original_metadata.clone(), 2),
        (Some(package.clone()), changed_metadata.clone(), 2),
        (Some(changed_mapping), original_metadata.clone(), 4),
        (Some(changed_source), original_metadata.clone(), 5),
        (Some(changed_package_digest), original_metadata.clone(), 6),
        (Some(changed_layer_digest), original_metadata.clone(), 7),
        (None, changed_metadata.clone(), 1),
        (Some(package), changed_metadata, 2),
    ];
    for (index, (package_metadata, metadata, expected)) in variants.into_iter().enumerate() {
        let revision_id = index as i64 + 1;
        deps.component_repo
            .update(
                ComponentRevisionRecord {
                    revision_id,
                    binary_hash,
                    package_metadata: package_metadata.map(Json),
                    metadata: Blob::new(metadata),
                    ..revision.clone()
                },
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(
            deps.component_repo
                .find_executable_revision(revision.component_id, revision_id)
                .await
                .unwrap(),
            Some(expected),
            "revision {revision_id}",
        );
    }
    for (component_id, target, expected) in [
        (revision.component_id, 0, Some(0)),
        (revision.component_id, 1, Some(1)),
        (revision.component_id, 2, Some(2)),
        (other.revision.component_id, 0, Some(0)),
        (revision.component_id, -1, None),
        (revision.component_id, 10, None),
        (new_repo_uuid(), 9, None),
    ] {
        assert_eq!(
            deps.component_repo
                .find_executable_revision(component_id, target)
                .await
                .unwrap(),
            expected,
            "component {component_id}, revision {target}",
        );
    }
}

pub async fn test_component_stage(deps: &Deps) {
    let user = deps.create_account().await;
    let app = deps.create_application(user.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let app = deps
        .application_repo
        .get_by_id(env.application_id)
        .await
        .unwrap()
        .unwrap();
    let component_name = "test-component";
    let component_id = new_repo_uuid();

    let plugin = deps
        .plugin_repo
        .create(PluginRecord {
            plugin_id: new_repo_uuid(),
            account_id: app.account_id,
            name: "a".to_string(),
            version: "1.0.0".to_string(),
            audit: ImmutableAuditFields::new(user.revision.account_id),
            description: "".to_string(),
            icon: vec![],
            homepage: "".to_string(),
            plugin_type: 0,
            provided_wit_package: None,
            json_schema: None,
            validate_url: None,
            transform_url: None,
            component_id: None,
            component_revision_id: None,
            wasm_content_hash: None,
        })
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        deps.plugin_repo
            .create(PluginRecord {
                plugin_id: new_repo_uuid(),
                description: "must not overwrite the existing plugin".into(),
                ..plugin.clone()
            })
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        deps.plugin_repo
            .get_by_name_and_version(app.account_id, "a", "1.0.0")
            .await
            .unwrap()
            .unwrap()
            .plugin,
        plugin
    );

    assert_eq!(
        deps.plugin_repo
            .create(PluginRecord {
                name: "same-id-other-name".into(),
                ..plugin.clone()
            })
            .await
            .unwrap(),
        None
    );

    deps.plugin_repo
        .create(PluginRecord {
            plugin_id: new_repo_uuid(),
            account_id: app.account_id,
            name: "b".to_string(),
            version: "1.0.0".to_string(),
            audit: ImmutableAuditFields::new(user.revision.account_id),
            description: "".to_string(),
            icon: vec![],
            homepage: "".to_string(),
            plugin_type: 0,
            provided_wit_package: None,
            json_schema: None,
            validate_url: None,
            transform_url: None,
            component_id: None,
            component_revision_id: None,
            wasm_content_hash: None,
        })
        .await
        .unwrap()
        .unwrap();

    let revision_0 = ComponentRevisionRecord {
        component_id,
        revision_id: 0,
        hash: SqlBlake3Hash::empty(),
        audit: DeletableRevisionAuditFields::new(user.revision.account_id),
        size: 10.into(),
        metadata: Blob::new(ComponentMetadata::from_parts_with_tools(
            KnownExports::default(),
            vec![],
            vec![],
            std::collections::BTreeMap::new(),
            BTreeMap::from([(
                ToolName::try_from("grep").unwrap(),
                ToolDeploymentMetadata {
                    definition: Tool {
                        version: "1.0.0".to_string(),
                        requires_filesystem: false,
                        http_mount: None,
                        commands: CommandTree {
                            nodes: vec![CommandNode {
                                name: "grep".to_string(),
                                aliases: Vec::new(),
                                doc: Doc::default(),
                                http: None,
                                globals: Globals::default(),
                                subcommands: Vec::new(),
                                body: None,
                            }],
                        },
                        schema: SchemaGraph::empty(),
                    },
                    configuration: ToolDeclarationConfig {
                        tools: Default::default(),
                        provision: ToolProvisionConfig::default(),
                        binding: ToolBindingInput::default(),
                        initial_permissions: Default::default(),
                    },
                    components: BTreeSet::new(),
                    agents: BTreeSet::new(),
                },
            )]),
        )),

        object_store_key: "xys".to_string(),
        binary_hash: blake3::hash("test".as_bytes()).into(),
        package_metadata: None,
    }
    .with_updated_hash()
    .unwrap();

    let created_revision_0 = deps
        .component_repo
        .create(
            env.revision.environment_id,
            component_name,
            revision_0.clone(),
            Vec::new(),
        )
        .await
        .unwrap();
    let_assert!(created_revision_0 = created_revision_0);
    assert!(revision_0 == created_revision_0.revision);
    assert!(created_revision_0.environment_id == env.revision.environment_id);
    assert!(created_revision_0.name == component_name);

    let recreate = deps
        .component_repo
        .create(
            env.revision.environment_id,
            component_name,
            revision_0.clone(),
            Vec::new(),
        )
        .await;
    let_assert!(Err(ComponentRepoError::ComponentViolatesUniqueness) = recreate);

    let get_revision_0 = deps
        .component_repo
        .get_staged_by_id(component_id)
        .await
        .unwrap();
    let_assert!(Some(get_revision_0) = get_revision_0);
    assert!(revision_0 == get_revision_0.component.revision);
    assert!(get_revision_0.component.environment_id == env.revision.environment_id);
    assert!(get_revision_0.component.name == component_name);

    let get_revision_0 = deps
        .component_repo
        .get_staged_by_name(env.revision.environment_id, component_name)
        .await
        .unwrap();
    let_assert!(Some(get_revision_0) = get_revision_0);
    assert!(revision_0 == get_revision_0.revision);
    assert!(get_revision_0.environment_id == env.revision.environment_id);
    assert!(get_revision_0.name == component_name);

    let components = deps
        .component_repo
        .list_staged(env.revision.environment_id)
        .await
        .unwrap();
    assert!(components.len() == 1);
    assert!(components[0].revision == revision_0);
    assert!(components[0].environment_id == env.revision.environment_id);
    assert!(components[0].name == component_name);

    let revision_1 = ComponentRevisionRecord {
        revision_id: 1,
        size: 12345.into(),
        binary_hash: SqlBlake3Hash::empty(),
        package_metadata: None,
        ..revision_0.clone()
    }
    .with_updated_hash()
    .unwrap();

    let created_revision_1 = deps
        .component_repo
        .update(revision_1.clone(), Vec::new())
        .await
        .unwrap();
    let_assert!(created_revision_1 = created_revision_1);
    assert!(revision_1 == created_revision_1.revision);
    assert!(created_revision_1.environment_id == env.revision.environment_id);
    assert!(created_revision_1.name == component_name);

    let recreated_revision_1 = deps
        .component_repo
        .update(revision_1.clone(), Vec::new())
        .await;
    let_assert!(Err(ComponentRepoError::ConcurrentModification) = recreated_revision_1);

    let components = deps
        .component_repo
        .list_staged(env.revision.environment_id)
        .await
        .unwrap();
    assert!(components.len() == 1);
    assert!(components[0].revision == revision_1);

    let other_component_id = new_repo_uuid();
    let other_component_name = "test-component-other";
    let other_component_revision_0 = ComponentRevisionRecord {
        component_id: other_component_id,
        ..revision_0.clone()
    }
    .with_updated_hash()
    .unwrap();

    let created_other_component_0 = deps
        .component_repo
        .create(
            env.revision.environment_id,
            other_component_name,
            other_component_revision_0.clone(),
            Vec::new(),
        )
        .await
        .unwrap();
    assert!(created_other_component_0.revision == other_component_revision_0);

    let components = deps
        .component_repo
        .list_staged(env.revision.environment_id)
        .await
        .unwrap();

    assert!(components.len() == 2);
    assert!(components[0].revision == revision_1);
    assert!(components[1].revision == other_component_revision_0);

    for revision_id in [0, 1] {
        assert_eq!(
            deps.component_repo
                .find_executable_revision(component_id, revision_id)
                .await
                .unwrap(),
            Some(revision_id),
        );
    }

    let delete_with_old_revision = deps
        .component_repo
        .delete(user.revision.account_id, component_id, 1)
        .await;
    let_assert!(Err(ComponentRepoError::ConcurrentModification) = delete_with_old_revision);

    deps.component_repo
        .delete(user.revision.account_id, component_id, 2)
        .await
        .unwrap()
        .signal_new_events_available(deps.test_registry_change_notifier().as_ref());

    let components = deps
        .component_repo
        .list_staged(env.revision.environment_id)
        .await
        .unwrap();

    assert!(components.len() == 1);
    assert!(components[0].revision == other_component_revision_0);

    for revision_id in [1, 2] {
        let exact = deps
            .component_repo
            .get_by_id_and_revision(component_id, revision_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(exact.record.component.revision.revision_id, revision_id);
        assert_eq!(
            exact.record.component.revision.audit.deleted,
            revision_id == 2
        );
        assert!(exact.component_deleted_at.is_some());
        assert_eq!(exact.latest_deletion_revision, Some(2));
    }

    for revision_id in [0, 1, 2] {
        assert_eq!(
            deps.component_repo
                .find_executable_revision(component_id, revision_id)
                .await
                .unwrap(),
            None,
        );
    }

    let revision_after_delete = ComponentRevisionRecord {
        component_id: new_repo_uuid(),
        ..revision_0.clone()
    };
    let created_after_delete = deps
        .component_repo
        .create(
            env.revision.environment_id,
            component_name,
            revision_after_delete.clone(),
            Vec::new(),
        )
        .await
        .unwrap();
    let revision_after_delete = ComponentRevisionRecord {
        component_id: revision_0.component_id,
        revision_id: 3,
        ..revision_after_delete
    }
    .with_updated_hash()
    .unwrap();
    let_assert!(created_after_delete = created_after_delete);
    assert!(created_after_delete.revision == revision_after_delete);

    for (revision_id, expected) in [(0, None), (1, None), (2, None), (3, Some(3))] {
        assert_eq!(
            deps.component_repo
                .find_executable_revision(component_id, revision_id)
                .await
                .unwrap(),
            expected,
        );
    }

    let services = environment_service_deps(deps);
    for (revision_id, deleted) in [(0, false), (1, false), (2, true), (3, false)] {
        let exact = deps
            .component_repo
            .get_by_id_and_revision(component_id, revision_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(exact.record.component.revision.revision_id, revision_id);
        assert_eq!(exact.record.component.revision.audit.deleted, deleted);
        assert!(exact.component_deleted_at.is_none());
        assert_eq!(exact.latest_deletion_revision, Some(2));

        let public = services
            .component_service
            .get_component_revision(
                ComponentId(component_id),
                revision_id.try_into().unwrap(),
                &AuthCtx::System,
            )
            .await;
        if deleted {
            assert!(matches!(
                public,
                Err(golem_registry_service::services::component::ComponentError::ComponentNotFound(id))
                    if id == ComponentId(component_id)
            ));
        } else {
            assert_eq!(i64::from(public.unwrap().revision), revision_id);
        }
    }
}

pub async fn test_initial_permission_card_ids_by_account_are_unique(deps: &Deps) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;

    let component_id = ComponentId(new_repo_uuid());
    let agent_type = AgentTypeName("agent".to_string());
    let initial_card = PolymorphicCard {
        card_id: CardId(new_repo_uuid()),
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: Timestamp::now(),
        expires_at: None,
        system_card: false,
    };
    let metadata = ComponentMetadata::from_parts(
        KnownExports::default(),
        vec![],
        vec![],
        BTreeMap::from([(
            agent_type.clone(),
            AgentTypeProvisionConfig {
                initial_permissions: initial_card.clone(),
                env: BTreeMap::new(),
                config: Default::default(),
                plugins: Vec::new(),
                files: Vec::new(),
            },
        )]),
    );

    let created = deps
        .component_repo
        .create(
            env.revision.environment_id,
            "component",
            ComponentRevisionRecord {
                component_id: component_id.0,
                revision_id: ComponentRevision::INITIAL.into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
                size: 0.into(),
                metadata: Blob::new(metadata.clone()),
                object_store_key: "component".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            vec![CardRecord::polymorphic_creation(
                initial_card.clone(),
                Some(CardManagedBy::AgentInitial(CardManagedByAgentInitial {
                    component_id,
                    component_revision: ComponentRevision::INITIAL,
                    agent_type: agent_type.clone(),
                })),
            )],
        )
        .await
        .unwrap();
    let component_card_id = created
        .revision
        .metadata
        .value()
        .component_provision_config()
        .initial_permissions
        .card_id;

    deps.component_repo
        .update(
            ComponentRevisionRecord {
                component_id: component_id.0,
                revision_id: ComponentRevision::INITIAL.next().unwrap().into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
                size: 0.into(),
                metadata: Blob::new(metadata),
                object_store_key: "component".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            Vec::new(),
        )
        .await
        .unwrap();

    let ids = deps
        .component_repo
        .list_initial_permission_card_ids_by_account(owner.revision.account_id)
        .await
        .unwrap();
    assert_eq!(ids, vec![component_card_id, initial_card.card_id]);
}

pub async fn test_agent_initial_card_from_older_component_revision_remains_live(deps: &Deps) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let services = environment_service_deps(deps);

    let component_id = ComponentId(new_repo_uuid());
    let agent_type = AgentTypeName("agent".to_string());
    let initial_card = PolymorphicCard {
        card_id: CardId(new_repo_uuid()),
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: Timestamp::now(),
        expires_at: None,
        system_card: false,
    };
    let metadata_with_agent = ComponentMetadata::from_parts(
        KnownExports::default(),
        vec![],
        vec![],
        BTreeMap::from([(
            agent_type.clone(),
            AgentTypeProvisionConfig {
                initial_permissions: initial_card.clone(),
                env: BTreeMap::new(),
                config: Default::default(),
                plugins: Vec::new(),
                files: Vec::new(),
            },
        )]),
    );

    deps.component_repo
        .create(
            env.revision.environment_id,
            "component",
            ComponentRevisionRecord {
                component_id: component_id.0,
                revision_id: ComponentRevision::INITIAL.into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
                size: 0.into(),
                metadata: Blob::new(metadata_with_agent),
                object_store_key: "component".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            vec![CardRecord::polymorphic_creation(
                initial_card.clone(),
                Some(CardManagedBy::AgentInitial(CardManagedByAgentInitial {
                    component_id,
                    component_revision: ComponentRevision::INITIAL,
                    agent_type: agent_type.clone(),
                })),
            )],
        )
        .await
        .unwrap();

    let derived_parent_id = CardId::new();
    let mut provenance = runtime_card_provenance();
    provenance.environment_id = EnvironmentId(env.revision.environment_id);
    services
        .card_service
        .create_runtime_card(
            runtime_card(derived_parent_id, vec![initial_card.card_id]),
            provenance.clone(),
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let updated = deps
        .component_repo
        .update(
            ComponentRevisionRecord {
                component_id: component_id.0,
                revision_id: ComponentRevision::INITIAL.next().unwrap().into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
                size: 0.into(),
                metadata: Blob::new(ComponentMetadata::default()),
                object_store_key: "component".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            Vec::new(),
        )
        .await
        .unwrap();
    let current_component_card_id = updated
        .revision
        .metadata
        .value()
        .component_provision_config()
        .initial_permissions
        .card_id;

    assert!(
        deps.component_repo
            .list_staged(env.revision.environment_id)
            .await
            .unwrap()[0]
            .revision
            .metadata
            .clone()
            .into_value()
            .agent_type_provision_configs()
            .is_empty(),
        "the current live component revision no longer has an agent-initial source entry"
    );

    let ids = deps
        .component_repo
        .list_initial_permission_card_ids_by_account(owner.revision.account_id)
        .await
        .unwrap();
    assert_eq!(
        ids,
        vec![current_component_card_id],
        "the staged-card listing contains the current component card but not the older agent card"
    );

    assert_eq!(
        services
            .card_service
            .get_cards(vec![initial_card.card_id])
            .await
            .unwrap()
            .into_iter()
            .map(|card| card.card_id())
            .collect::<Vec<_>>(),
        vec![initial_card.card_id],
        "agents can keep using cards from their component revision after a newer revision is staged"
    );
    assert_eq!(
        services
            .card_service
            .existing(vec![initial_card.card_id])
            .await
            .unwrap(),
        vec![initial_card.card_id],
        "older-revision agent-initial cards remain authoritative"
    );

    let card_repo: Arc<dyn CardRepo> = match &deps.test_db {
        TestDb::Postgres(pool) => Arc::new(DbCardRepo::new(pool.clone())),
        TestDb::Sqlite(pool) => Arc::new(DbCardRepo::new(pool.clone())),
    };
    assert!(
        card_repo.get(initial_card.card_id).await.unwrap().is_some(),
        "the older revision's agent-initial card remains physically stored"
    );
    let child_id = CardId::new();
    services
        .card_service
        .create_runtime_card(
            runtime_card(child_id, vec![initial_card.card_id]),
            runtime_card_provenance(),
            &AuthCtx::System,
        )
        .await
        .unwrap();
    assert!(
        card_repo.get(child_id).await.unwrap().is_some(),
        "runtime derivation from an older-revision agent-initial card remains valid"
    );

    let transitive_child_id = CardId::new();
    services
        .card_service
        .create_runtime_card(
            runtime_card(transitive_child_id, vec![derived_parent_id]),
            provenance,
            &AuthCtx::System,
        )
        .await
        .unwrap();
    assert!(
        card_repo.get(transitive_child_id).await.unwrap().is_some(),
        "runtime descendants of an older-revision card remain live"
    );

    let account_cards = services
        .card_service
        .list_account_cards(
            AccountId(owner.revision.account_id),
            AccountCardFilter {
                root: false,
                permission_share: false,
                environment_default: false,
                agent_initial: true,
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();
    assert!(
        account_cards.is_empty(),
        "account card listing is a view of the currently staged component revision"
    );
}

pub async fn test_initial_permission_card_ids_by_account_excludes_deleted_components(deps: &Deps) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;

    let component_id = ComponentId(new_repo_uuid());
    let agent_type = AgentTypeName("agent".to_string());
    let initial_card = PolymorphicCard {
        card_id: CardId(new_repo_uuid()),
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: Timestamp::now(),
        expires_at: None,
        system_card: false,
    };
    let metadata = ComponentMetadata::from_parts(
        KnownExports::default(),
        vec![],
        vec![],
        BTreeMap::from([(
            agent_type.clone(),
            AgentTypeProvisionConfig {
                initial_permissions: initial_card.clone(),
                env: BTreeMap::new(),
                config: Default::default(),
                plugins: Vec::new(),
                files: Vec::new(),
            },
        )]),
    );

    let created = deps
        .component_repo
        .create(
            env.revision.environment_id,
            "component",
            ComponentRevisionRecord {
                component_id: component_id.0,
                revision_id: ComponentRevision::INITIAL.into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
                size: 0.into(),
                metadata: Blob::new(metadata),
                object_store_key: "component".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            vec![CardRecord::polymorphic_creation(
                initial_card.clone(),
                Some(CardManagedBy::AgentInitial(CardManagedByAgentInitial {
                    component_id,
                    component_revision: ComponentRevision::INITIAL,
                    agent_type: agent_type.clone(),
                })),
            )],
        )
        .await
        .unwrap();
    let component_card_id = created
        .revision
        .metadata
        .value()
        .component_provision_config()
        .initial_permissions
        .card_id;

    let ids = deps
        .component_repo
        .list_initial_permission_card_ids_by_account(owner.revision.account_id)
        .await
        .unwrap();
    assert_eq!(ids, vec![component_card_id, initial_card.card_id]);

    deps.component_repo
        .delete(owner.revision.account_id, component_id.0, 1)
        .await
        .unwrap()
        .signal_new_events_available(deps.test_registry_change_notifier().as_ref());

    let ids = deps
        .component_repo
        .list_initial_permission_card_ids_by_account(owner.revision.account_id)
        .await
        .unwrap();
    assert!(ids.is_empty());
}

pub async fn test_deleted_component_agent_initial_card_is_not_reported_existing(deps: &Deps) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let services = environment_service_deps(deps);

    let component_id = ComponentId(new_repo_uuid());
    let agent_type = AgentTypeName("agent".to_string());
    let initial_card = PolymorphicCard {
        card_id: CardId(new_repo_uuid()),
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: Timestamp::now(),
        expires_at: None,
        system_card: false,
    };
    let metadata = ComponentMetadata::from_parts(
        KnownExports::default(),
        vec![],
        vec![],
        BTreeMap::from([(
            agent_type.clone(),
            AgentTypeProvisionConfig {
                initial_permissions: initial_card.clone(),
                env: BTreeMap::new(),
                config: Default::default(),
                plugins: Vec::new(),
                files: Vec::new(),
            },
        )]),
    );

    let created = deps
        .component_repo
        .create(
            env.revision.environment_id,
            "component",
            ComponentRevisionRecord {
                component_id: component_id.0,
                revision_id: ComponentRevision::INITIAL.into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
                size: 0.into(),
                metadata: Blob::new(metadata),
                object_store_key: "component".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            vec![CardRecord::polymorphic_creation(
                initial_card.clone(),
                Some(CardManagedBy::AgentInitial(CardManagedByAgentInitial {
                    component_id,
                    component_revision: ComponentRevision::INITIAL,
                    agent_type: agent_type.clone(),
                })),
            )],
        )
        .await
        .unwrap();
    let component_card_id = created
        .revision
        .metadata
        .value()
        .component_provision_config()
        .initial_permissions
        .card_id;

    assert_eq!(
        deps.component_repo
            .list_initial_permission_card_ids_by_account(owner.revision.account_id)
            .await
            .unwrap(),
        vec![component_card_id, initial_card.card_id]
    );

    deps.component_repo
        .delete(owner.revision.account_id, component_id.0, 1)
        .await
        .unwrap()
        .signal_new_events_available(deps.test_registry_change_notifier().as_ref());

    assert!(
        deps.component_repo
            .list_initial_permission_card_ids_by_account(owner.revision.account_id)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        services
            .card_service
            .get_cards(vec![initial_card.card_id])
            .await
            .unwrap()
            .is_empty(),
        "deleted component agent-initial cards are no longer account cards and must not remain live through batch_get_cards"
    );
    assert!(
        services
            .card_service
            .existing(vec![initial_card.card_id])
            .await
            .unwrap()
            .is_empty(),
        "deleted component agent-initial cards are no longer account cards and must not remain live through existing"
    );
}

pub async fn test_component_delete_does_not_revoke_reused_agent_initial_card_id(deps: &Deps) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let services = environment_service_deps(deps);

    let component_id = ComponentId(new_repo_uuid());
    let agent_type = AgentTypeName("agent".to_string());
    let reused_card_id = CardId(new_repo_uuid());
    let initial_card = PolymorphicCard {
        card_id: reused_card_id,
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: Timestamp::now(),
        expires_at: None,
        system_card: false,
    };
    let metadata = ComponentMetadata::from_parts(
        KnownExports::default(),
        vec![],
        vec![],
        BTreeMap::from([(
            agent_type.clone(),
            AgentTypeProvisionConfig {
                initial_permissions: initial_card.clone(),
                env: BTreeMap::new(),
                config: Default::default(),
                plugins: Vec::new(),
                files: Vec::new(),
            },
        )]),
    );

    deps.component_repo
        .create(
            env.revision.environment_id,
            "component-with-reused-card-id",
            ComponentRevisionRecord {
                component_id: component_id.0,
                revision_id: ComponentRevision::INITIAL.into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
                size: 0.into(),
                metadata: Blob::new(metadata),
                object_store_key: "component-with-reused-card-id".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            vec![CardRecord::polymorphic_creation(
                initial_card.clone(),
                Some(CardManagedBy::AgentInitial(CardManagedByAgentInitial {
                    component_id,
                    component_revision: ComponentRevision::INITIAL,
                    agent_type,
                })),
            )],
        )
        .await
        .unwrap();

    services
        .card_service
        .revoke_card(reused_card_id, &AuthCtx::System)
        .await
        .unwrap();

    let mut provenance = runtime_card_provenance();
    provenance.environment_id = EnvironmentId(env.revision.environment_id);
    services
        .card_service
        .create_runtime_card(
            runtime_card(reused_card_id, Vec::new()),
            provenance.clone(),
            &AuthCtx::System,
        )
        .await
        .unwrap();
    let child_id = CardId::new();
    services
        .card_service
        .create_runtime_card(
            runtime_card(child_id, vec![reused_card_id]),
            provenance,
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let deleted = deps
        .component_repo
        .delete(owner.revision.account_id, component_id.0, 1)
        .await
        .unwrap()
        .signal_new_events_available(deps.test_registry_change_notifier().as_ref());

    assert!(
        !deleted.contains(&reused_card_id) && !deleted.contains(&child_id),
        "component deletion must only revoke roots still managed as AgentInitial cards and their descendants"
    );
    assert_eq!(
        services
            .card_service
            .existing(vec![reused_card_id, child_id])
            .await
            .unwrap(),
        vec![reused_card_id, child_id],
        "reusing a revoked card ID for an unrelated runtime card must not make it part of the component's revocation tree"
    );
}

pub async fn test_initial_permission_card_ids_by_account_excludes_pre_recreate_revisions(
    deps: &Deps,
) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let services = environment_service_deps(deps);

    let component_id = ComponentId(new_repo_uuid());
    let agent_type = AgentTypeName("agent".to_string());
    let initial_card = PolymorphicCard {
        card_id: CardId(new_repo_uuid()),
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: Timestamp::now(),
        expires_at: None,
        system_card: false,
    };
    let metadata = ComponentMetadata::from_parts(
        KnownExports::default(),
        vec![],
        vec![],
        BTreeMap::from([(
            agent_type.clone(),
            AgentTypeProvisionConfig {
                initial_permissions: initial_card.clone(),
                env: BTreeMap::new(),
                config: Default::default(),
                plugins: Vec::new(),
                files: Vec::new(),
            },
        )]),
    );

    deps.component_repo
        .create(
            env.revision.environment_id,
            "component",
            ComponentRevisionRecord {
                component_id: component_id.0,
                revision_id: ComponentRevision::INITIAL.into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
                size: 0.into(),
                metadata: Blob::new(metadata),
                object_store_key: "component".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            vec![CardRecord::polymorphic_creation(
                initial_card.clone(),
                Some(CardManagedBy::AgentInitial(CardManagedByAgentInitial {
                    component_id,
                    component_revision: ComponentRevision::INITIAL,
                    agent_type: agent_type.clone(),
                })),
            )],
        )
        .await
        .unwrap();

    let descendant_id = CardId::new();
    let mut provenance = runtime_card_provenance();
    provenance.environment_id = EnvironmentId(env.revision.environment_id);
    services
        .card_service
        .create_runtime_card(
            runtime_card(descendant_id, vec![initial_card.card_id]),
            provenance.clone(),
            &AuthCtx::System,
        )
        .await
        .unwrap();

    deps.component_repo
        .delete(owner.revision.account_id, component_id.0, 1)
        .await
        .unwrap()
        .signal_new_events_available(deps.test_registry_change_notifier().as_ref());

    let recreated = deps
        .component_repo
        .create(
            env.revision.environment_id,
            "component",
            ComponentRevisionRecord {
                component_id: new_repo_uuid(),
                revision_id: ComponentRevision::INITIAL.into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
                size: 0.into(),
                metadata: Blob::new(ComponentMetadata::default()),
                object_store_key: "component-recreated".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            Vec::new(),
        )
        .await
        .unwrap();
    let recreated_component_card_id = recreated
        .revision
        .metadata
        .value()
        .component_provision_config()
        .initial_permissions
        .card_id;

    let ids = deps
        .component_repo
        .list_initial_permission_card_ids_by_account(owner.revision.account_id)
        .await
        .unwrap();
    assert_eq!(
        ids,
        vec![recreated_component_card_id],
        "the recreated component card must appear without agent cards from the deleted incarnation"
    );
    assert!(
        services
            .card_service
            .get_cards(vec![initial_card.card_id])
            .await
            .unwrap()
            .is_empty(),
        "agent-initial cards from a deleted component incarnation must not remain live through batch_get_cards after same-name recreation"
    );
    assert!(
        services
            .card_service
            .existing(vec![initial_card.card_id])
            .await
            .unwrap()
            .is_empty(),
        "agent-initial cards from a deleted component incarnation must not be reported as existing after same-name recreation"
    );

    assert!(
        services
            .card_service
            .existing(vec![descendant_id])
            .await
            .unwrap()
            .is_empty(),
        "runtime descendants from a deleted component incarnation must not remain authoritative after same-name recreation"
    );

    let rejected_card_id = CardId::new();
    let error = services
        .card_service
        .create_runtime_card(
            runtime_card(rejected_card_id, vec![descendant_id]),
            provenance,
            &AuthCtx::System,
        )
        .await
        .unwrap_err();
    assert!(matches!(error, CardError::CardNotFound(id) if id == descendant_id));

    let card_repo: Arc<dyn CardRepo> = match &deps.test_db {
        TestDb::Postgres(pool) => Arc::new(DbCardRepo::new(pool.clone())),
        TestDb::Sqlite(pool) => Arc::new(DbCardRepo::new(pool.clone())),
    };
    assert!(
        card_repo.get(descendant_id).await.unwrap().is_none(),
        "component deletion must physically remove runtime descendants"
    );
    assert!(card_repo.get(rejected_card_id).await.unwrap().is_none());
}

pub async fn test_http_api_deployment_stage(deps: &Deps) {
    let user = deps.create_account().await;
    let app = deps.create_application(user.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let domain = "test-host-1.com";
    let deployment_id = new_repo_uuid();

    let revision_0 = HttpApiDeploymentRevisionRecord {
        http_api_deployment_id: deployment_id,
        revision_id: 0,
        hash: SqlBlake3Hash::empty(),
        audit: DeletableRevisionAuditFields::new(user.revision.account_id),
        data: Blob::new(HttpApiDeploymentData {
            tools: BTreeMap::new(),
            scheme: golem_common::model::http_api_deployment::HttpApiDeploymentScheme::Http,
            agents: BTreeMap::from_iter([(
                AgentTypeName("test-agent".to_string()),
                HttpApiDeploymentAgentOptions::default(),
            )]),
            webhooks_prefix: "/webhooks/".to_string(),
            openapi_endpoint_prefix: "/".to_string(),
        }),
    }
    .with_updated_hash()
    .unwrap();

    let created_revision_0 = deps
        .http_api_deployment_repo
        .create(env.revision.environment_id, domain, revision_0.clone())
        .await
        .unwrap();

    assert!(revision_0 == created_revision_0.revision);
    assert!(created_revision_0.environment_id == env.revision.environment_id);
    assert!(created_revision_0.domain == domain);

    let recreate = deps
        .http_api_deployment_repo
        .create(env.revision.environment_id, domain, revision_0.clone())
        .await;

    let_assert!(Err(HttpApiDeploymentRepoError::ApiDeploymentViolatesUniqueness) = recreate);

    let get_revision_0 = deps
        .http_api_deployment_repo
        .get_staged_by_id(deployment_id)
        .await
        .unwrap();
    let_assert!(Some(get_revision_0) = get_revision_0);
    assert!(revision_0 == get_revision_0.deployment.revision);
    assert!(get_revision_0.deployment.environment_id == env.revision.environment_id);
    assert!(get_revision_0.deployment.domain == domain);

    let get_revision_0 = deps
        .http_api_deployment_repo
        .get_staged_by_domain(env.revision.environment_id, domain)
        .await
        .unwrap();
    let_assert!(Some(get_revision_0) = get_revision_0);
    assert!(revision_0 == get_revision_0.revision);
    assert!(get_revision_0.environment_id == env.revision.environment_id);
    assert!(get_revision_0.domain == domain);

    let deployments = deps
        .http_api_deployment_repo
        .list_staged(env.revision.environment_id)
        .await
        .unwrap();
    assert!(deployments.len() == 1);
    assert!(deployments[0].revision == revision_0);
    assert!(deployments[0].environment_id == env.revision.environment_id);
    assert!(deployments[0].domain == domain);

    let revision_1 = HttpApiDeploymentRevisionRecord {
        revision_id: 1,
        hash: SqlBlake3Hash::empty(),
        ..revision_0.clone()
    }
    .with_updated_hash()
    .unwrap();

    let created_revision_1 = deps
        .http_api_deployment_repo
        .update(revision_1.clone())
        .await
        .unwrap();

    assert!(revision_1 == created_revision_1.revision);
    assert!(created_revision_1.environment_id == env.revision.environment_id);
    assert!(created_revision_1.domain == domain);

    let recreated_revision_1 = deps
        .http_api_deployment_repo
        .update(revision_1.clone())
        .await;

    let_assert!(Err(HttpApiDeploymentRepoError::ConcurrentModification) = recreated_revision_1);

    let deployments = deps
        .http_api_deployment_repo
        .list_staged(env.revision.environment_id)
        .await
        .unwrap();

    assert!(deployments.len() == 1);
    assert!(deployments[0].revision == revision_1);

    let other_deployment_id = new_repo_uuid();
    let other_domain = "test-host-2.com";
    let other_deployment_revision_0 = HttpApiDeploymentRevisionRecord {
        http_api_deployment_id: other_deployment_id,
        ..revision_0.clone()
    }
    .with_updated_hash()
    .unwrap();

    let created_other_deployment_0 = deps
        .http_api_deployment_repo
        .create(
            env.revision.environment_id,
            other_domain,
            other_deployment_revision_0.clone(),
        )
        .await
        .unwrap();
    assert!(created_other_deployment_0.revision == other_deployment_revision_0);

    let deployments = deps
        .http_api_deployment_repo
        .list_staged(env.revision.environment_id)
        .await
        .unwrap();

    assert!(deployments.len() == 2);
    assert!(deployments[0].revision == revision_1);
    assert!(deployments[1].revision == other_deployment_revision_0);

    let delete_with_old_revision = deps
        .http_api_deployment_repo
        .delete(user.revision.account_id, deployment_id, 1)
        .await;

    let_assert!(Err(HttpApiDeploymentRepoError::ConcurrentModification) = delete_with_old_revision);

    deps.http_api_deployment_repo
        .delete(user.revision.account_id, deployment_id, 2)
        .await
        .unwrap();

    let deployments = deps
        .http_api_deployment_repo
        .list_staged(env.revision.environment_id)
        .await
        .unwrap();

    assert!(deployments.len() == 1);
    assert!(deployments[0].revision == other_deployment_revision_0);

    let revision_after_delete = HttpApiDeploymentRevisionRecord {
        http_api_deployment_id: new_repo_uuid(),
        ..revision_0.clone()
    };
    let created_after_delete = deps
        .http_api_deployment_repo
        .create(
            env.revision.environment_id,
            domain,
            revision_after_delete.clone(),
        )
        .await
        .unwrap();
    let revision_after_delete = HttpApiDeploymentRevisionRecord {
        http_api_deployment_id: revision_0.http_api_deployment_id,
        revision_id: 3,
        ..revision_after_delete
    };
    assert!(created_after_delete.revision == revision_after_delete);
}

pub async fn test_account_resource_override_clear_falls_back_to_plan(deps: &Deps) {
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let mut plan = deps
        .plan_repo
        .get_by_id(account.revision.plan_id)
        .await
        .unwrap()
        .unwrap();
    plan.max_memory_per_worker = 100.into();
    plan.max_memory_per_worker_ceiling = 1_000.into();
    plan.max_memory_per_worker_user_configurable = true;
    plan.max_disk_space_per_worker_enabled = true;
    plan.max_disk_space_per_worker = 200.into();
    plan.max_disk_space_per_worker_ceiling = 2_000.into();
    plan.max_disk_space_per_worker_user_configurable = true;
    deps.plan_repo.create_or_update(plan).await.unwrap();

    for (dimension, value) in [
        (AccountResourceOverrideDimension::MaxMemoryPerWorker, 500),
        (
            AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
            1_500,
        ),
    ] {
        deps.account_resource_override_repo
            .set_user_override(account_id, dimension, value, account_id)
            .await
            .unwrap();
    }

    let usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    let limits = usage
        .resource_limits(
            golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        )
        .unwrap();
    assert_eq!(limits.max_memory_per_worker, 500);
    assert_eq!(limits.max_disk_space_per_worker, 1_500);
    assert_eq!(
        usage.max_memory_per_worker.override_value,
        Some(finite_limit(500))
    );
    assert_eq!(
        usage.storage_limit.override_value,
        Some(finite_limit(1_500))
    );

    for dimension in [
        AccountResourceOverrideDimension::MaxMemoryPerWorker,
        AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
    ] {
        deps.account_resource_override_repo
            .delete(account_id, dimension)
            .await
            .unwrap();
    }

    let usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    let limits = usage
        .resource_limits(
            golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        )
        .unwrap();
    assert_eq!(limits.max_memory_per_worker, 100);
    assert_eq!(limits.max_disk_space_per_worker, 200);
    assert_eq!(usage.max_memory_per_worker.override_value, None);
    assert_eq!(usage.storage_limit.override_value, None);
}

pub async fn test_account_resource_override_resolution(deps: &Deps) {
    let account = deps.create_account().await;
    let now = SqlDateTime::now();

    deps.account_resource_override_repo
        .upsert(AccountResourceOverrideRecord {
            account_id: account.revision.account_id,
            dimension: AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
            source: AccountResourceOverrideSource::SelfService,
            override_value: 1234.into(),
            reason: AccountResourceOverrideReason::UserSelfServe,
            expires_at: None,
            created_by: account.revision.account_id,
            created_at: now.clone(),
        })
        .await
        .unwrap();
    deps.account_resource_override_repo
        .upsert(AccountResourceOverrideRecord {
            account_id: account.revision.account_id,
            dimension: AccountResourceOverrideDimension::MaxMemoryPerWorker,
            source: AccountResourceOverrideSource::SelfService,
            override_value: 1234.into(),
            reason: AccountResourceOverrideReason::UserSelfServe,
            expires_at: None,
            created_by: account.revision.account_id,
            created_at: now.clone(),
        })
        .await
        .unwrap();
    let assertion_now = SqlDateTime::now();
    assert_eq!(
        deps.account_resource_override_repo
            .get_active_value(
                account.revision.account_id,
                AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
                &assertion_now,
            )
            .await
            .unwrap()
            .map(|value| value.get()),
        Some(1234)
    );

    let usage = deps
        .account_usage_repo
        .get(account.revision.account_id, &assertion_now)
        .await
        .unwrap()
        .unwrap();
    assert!(
        usage
            .resource_limits(
                golem_service_base::clients::registry::ResourceUsageMetering::all_enabled()
            )
            .unwrap()
            .max_disk_space_per_worker
            == 1073741824
    );
    assert_eq!(
        usage.storage_limit.effective_value,
        finite_storage_limit(1073741824)
    );
    assert_eq!(usage.storage_limit.plan_default, finite_limit(1073741824));
    assert_eq!(usage.storage_limit.override_value, None);
    assert_eq!(usage.max_memory_per_worker.override_value, None);
    assert_eq!(
        usage
            .resource_limits(
                golem_service_base::clients::registry::ResourceUsageMetering::all_enabled()
            )
            .unwrap()
            .max_memory_per_worker,
        4000
    );

    deps.account_resource_override_repo
        .upsert(AccountResourceOverrideRecord {
            account_id: account.revision.account_id,
            dimension: AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
            source: AccountResourceOverrideSource::SelfService,
            override_value: 5678.into(),
            reason: AccountResourceOverrideReason::UserSelfServe,
            expires_at: Some(SqlDateTime::new(
                Timestamp::now() - jiff::SignedDuration::from_secs(1),
            )),
            created_by: account.revision.account_id,
            created_at: now.clone(),
        })
        .await
        .unwrap();
    deps.account_resource_override_repo
        .upsert(AccountResourceOverrideRecord {
            account_id: account.revision.account_id,
            dimension: AccountResourceOverrideDimension::MaxMemoryPerWorker,
            source: AccountResourceOverrideSource::SelfService,
            override_value: 5678.into(),
            reason: AccountResourceOverrideReason::UserSelfServe,
            expires_at: Some(SqlDateTime::new(
                Timestamp::now() - jiff::SignedDuration::from_secs(1),
            )),
            created_by: account.revision.account_id,
            created_at: now.clone(),
        })
        .await
        .unwrap();
    let expiry_assertion_now = SqlDateTime::now();
    assert_eq!(
        deps.account_resource_override_repo
            .get_active_value(
                account.revision.account_id,
                AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
                &expiry_assertion_now,
            )
            .await
            .unwrap(),
        None
    );

    let usage = deps
        .account_usage_repo
        .get(account.revision.account_id, &expiry_assertion_now)
        .await
        .unwrap()
        .unwrap();
    assert!(
        usage
            .resource_limits(
                golem_service_base::clients::registry::ResourceUsageMetering::all_enabled()
            )
            .unwrap()
            .max_disk_space_per_worker
            == 1073741824
    );
    assert_eq!(
        usage.storage_limit.effective_value,
        finite_storage_limit(1073741824)
    );
    assert_eq!(usage.storage_limit.override_value, None);
    assert_eq!(usage.max_memory_per_worker.override_value, None);
    assert_eq!(
        usage
            .resource_limits(
                golem_service_base::clients::registry::ResourceUsageMetering::all_enabled()
            )
            .unwrap()
            .max_memory_per_worker,
        4000
    );
}

static ADMIN_GRANT_CLEANUP_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn assign_grant_test_plan(deps: &Deps, account: &AccountExtRevisionRecord) -> PlanRecord {
    let mut plan = deps
        .plan_repo
        .get_by_id(account.revision.plan_id)
        .await
        .unwrap()
        .unwrap();
    plan.plan_id = new_repo_uuid();
    plan.name = format!("GRANT_TEST_PLAN_{}", plan.plan_id);
    plan.monthly_compute_gcu = 2.into();
    plan.monthly_memory_gb_seconds = 6000.into();
    plan.monthly_durable_storage_gb_month = 3.into();
    plan.monthly_ephemeral_storage_gb_month = 4.into();
    plan.max_memory_per_worker = 4000.into();
    plan.max_memory_per_worker_ceiling = u64::MAX.into();
    plan.max_memory_per_worker_user_configurable = true;
    plan.max_disk_space_per_worker_enabled = true;
    plan.max_disk_space_per_worker = 1073741824.into();
    plan.max_disk_space_per_worker_ceiling = 1073741824.into();
    plan.max_disk_space_per_worker_user_configurable = false;
    deps.plan_repo.create_or_update(plan.clone()).await.unwrap();
    deps.account_service()
        .set_plan(
            AccountId(account.revision.account_id),
            AccountSetPlan {
                current_revision: AccountRevision::INITIAL,
                plan: PlanId(plan.plan_id),
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();
    plan
}

pub async fn test_admin_resource_grants_resolve_all_dimensions_and_preserve_owner_values(
    deps: &Deps,
) {
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let mut plan = assign_grant_test_plan(deps, &account).await;
    let plan_id = plan.plan_id;
    plan.max_memory_per_worker = 100.into();
    plan.max_memory_per_worker_ceiling = 400.into();
    plan.max_memory_per_worker_user_configurable = true;
    plan.max_disk_space_per_worker_enabled = true;
    plan.max_disk_space_per_worker = 100.into();
    plan.max_disk_space_per_worker_ceiling = 200.into();
    plan.max_disk_space_per_worker_user_configurable = true;
    deps.plan_repo.create_or_update(plan).await.unwrap();

    for dimension in [
        AccountResourceOverrideDimension::MaxMemoryPerWorker,
        AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
    ] {
        deps.account_resource_override_repo
            .set_user_override(account_id, dimension, 150, account_id)
            .await
            .unwrap();
    }

    let grants = [
        (AccountResourceOverrideDimension::MonthlyComputeGcu, 5),
        (
            AccountResourceOverrideDimension::MonthlyMemoryGbSeconds,
            7000,
        ),
        (
            AccountResourceOverrideDimension::MonthlyDurableStorageGbMonth,
            5,
        ),
        (
            AccountResourceOverrideDimension::MonthlyEphemeralStorageGbMonth,
            6,
        ),
        (AccountResourceOverrideDimension::MaxMemoryPerWorker, 300),
        (AccountResourceOverrideDimension::MaxDiskSpacePerWorker, 300),
    ];
    for (dimension, value) in grants {
        let change = deps
            .account_resource_override_repo
            .set_admin_grant(
                account_id,
                dimension,
                value,
                AdminResourceGrantReason::Support,
                None,
                account_id,
            )
            .await
            .unwrap();
        assert_eq!(
            change.event_type,
            AdminResourceGrantEventType::OverrideGranted
        );
        assert_eq!(change.new_value, finite_change_value(value));
    }

    let mut updated_plan = deps.plan_repo.get_by_id(plan_id).await.unwrap().unwrap();
    updated_plan.monthly_compute_gcu = 4.into();
    updated_plan.monthly_memory_gb_seconds = 6000.into();
    updated_plan.monthly_durable_storage_gb_month = 4.into();
    updated_plan.monthly_ephemeral_storage_gb_month = 5.into();
    deps.plan_repo.create_or_update(updated_plan).await.unwrap();

    let mut current_usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    current_usage.metering = Some(ResourceUsageMetering::all_enabled());
    deps.account_usage_repo.add(&current_usage).await.unwrap();

    let usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        usage.max_memory_per_worker.override_value,
        Some(finite_limit(150))
    );
    assert_eq!(
        usage.max_memory_per_worker.effective_value,
        finite_limit(300)
    );
    assert_eq!(usage.storage_limit.override_value, Some(finite_limit(150)));
    assert_eq!(
        usage.storage_limit.effective_value,
        finite_storage_limit(300)
    );
    assert_eq!(
        usage
            .resource_limits(
                golem_service_base::clients::registry::ResourceUsageMetering::all_enabled()
            )
            .unwrap()
            .max_memory_per_worker,
        300
    );
    assert_eq!(
        usage
            .resource_limits(
                golem_service_base::clients::registry::ResourceUsageMetering::all_enabled()
            )
            .unwrap()
            .max_disk_space_per_worker,
        300
    );

    let policy = deps
        .account_usage_service()
        .get_resource_policy(AccountId(account_id), &AuthCtx::System)
        .await
        .unwrap();
    assert_eq!(policy.monthly.compute_gcu.plan_amount, Some(4));
    assert_eq!(policy.monthly.compute_gcu.resolved_monthly_amount, Some(5));
    assert!(policy.monthly.compute_gcu.active_admin_grant.is_some());
    assert_eq!(policy.monthly.memory_gb_seconds.plan_amount, Some(6000));
    assert_eq!(
        policy.monthly.memory_gb_seconds.resolved_monthly_amount,
        Some(7000)
    );
    assert!(
        policy
            .monthly
            .memory_gb_seconds
            .active_admin_grant
            .is_some()
    );
    assert_eq!(
        policy
            .monthly
            .durable_storage_gb_month
            .resolved_monthly_amount,
        Some(5)
    );
    assert_eq!(
        policy
            .monthly
            .ephemeral_storage_gb_month
            .resolved_monthly_amount,
        Some(6)
    );
    assert_eq!(policy.monthly_usage_mode, MonthlyUsageMode::HardLimit);

    deps.account_resource_override_repo
        .set_user_override(
            account_id,
            AccountResourceOverrideDimension::MaxMemoryPerWorker,
            300,
            account_id,
        )
        .await
        .unwrap();
    let active = deps
        .account_resource_override_repo
        .get_active_admin_grants(account_id, &SqlDateTime::now())
        .await
        .unwrap();
    assert_eq!(active.len(), grants.len());
    let events = deps
        .account_resource_override_repo
        .get_admin_grant_events(account_id)
        .await
        .unwrap();
    assert_eq!(events.len(), grants.len());
    assert!(
        events
            .iter()
            .all(|event| event.event_type == AdminResourceGrantEventType::OverrideGranted)
    );
    deps.account_resource_override_repo
        .set_admin_grant(
            account_id,
            AccountResourceOverrideDimension::MaxMemoryPerWorker,
            350,
            AdminResourceGrantReason::Support,
            None,
            account_id,
        )
        .await
        .unwrap();

    let clear = deps
        .account_resource_override_repo
        .clear_admin_grant(
            account_id,
            AccountResourceOverrideDimension::MaxMemoryPerWorker,
            account_id,
        )
        .await
        .unwrap();
    assert_eq!(
        clear.event_type,
        AdminResourceGrantEventType::OverrideCleared
    );
    assert_eq!(clear.old_value, 350);
    assert_eq!(clear.new_value, finite_change_value(300));
    let usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        usage.max_memory_per_worker.override_value,
        Some(finite_limit(300))
    );
    assert_eq!(
        usage.max_memory_per_worker.effective_value,
        finite_limit(300)
    );

    for (dimension, value) in grants {
        if dimension == AccountResourceOverrideDimension::MaxMemoryPerWorker {
            continue;
        }
        let clear = deps
            .account_resource_override_repo
            .clear_admin_grant(account_id, dimension, account_id)
            .await
            .unwrap();
        assert_eq!(
            clear.event_type,
            AdminResourceGrantEventType::OverrideCleared
        );
        assert_eq!(clear.old_value, value);
    }

    assert!(
        deps.account_resource_override_repo
            .get_active_admin_grants(account_id, &SqlDateTime::now())
            .await
            .unwrap()
            .is_empty()
    );
    let usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(usage.storage_limit.override_value, Some(finite_limit(150)));
    assert_eq!(
        usage.storage_limit.effective_value,
        finite_storage_limit(150)
    );
    let policy = deps
        .account_usage_service()
        .get_resource_policy(AccountId(account_id), &AuthCtx::System)
        .await
        .unwrap();
    assert_eq!(policy.monthly.compute_gcu.resolved_monthly_amount, Some(4));
    assert_eq!(
        policy.monthly.memory_gb_seconds.resolved_monthly_amount,
        Some(6000)
    );
    assert_eq!(
        policy
            .monthly
            .durable_storage_gb_month
            .resolved_monthly_amount,
        Some(4)
    );
    assert_eq!(
        policy
            .monthly
            .ephemeral_storage_gb_month
            .resolved_monthly_amount,
        Some(5)
    );
}

pub async fn test_owner_override_mutations_include_active_admin_grant_metadata(deps: &Deps) {
    use golem_common::model::card::owner::AccountOwnerPattern;
    use golem_common::model::card::recipient::RecipientPattern;
    use golem_common::model::card::{
        AccountResourcePattern, AccountUsageResourcePattern, ClassPermissionPattern,
        EffectiveSurface, PermissionPattern,
    };
    use golem_registry_service::services::account_resource_override::AccountResourceOverrideService;
    use golem_service_base::model::auth::UserAuthCtx;

    let account = deps.create_account().await;
    let account_id = AccountId(account.revision.account_id);
    let mut plan = assign_grant_test_plan(deps, &account).await;
    plan.max_memory_per_worker = 100.into();
    plan.max_memory_per_worker_ceiling = 200.into();
    plan.max_disk_space_per_worker = 100.into();
    plan.max_disk_space_per_worker_ceiling = 200.into();
    plan.max_disk_space_per_worker_user_configurable = true;
    deps.plan_repo.create_or_update(plan.clone()).await.unwrap();
    for dimension in [
        AccountResourceOverrideDimension::MaxMemoryPerWorker,
        AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
    ] {
        deps.account_resource_override_repo
            .set_admin_grant(
                account_id.0,
                dimension,
                300,
                AdminResourceGrantReason::Support,
                None,
                account_id.0,
            )
            .await
            .unwrap();
    }
    let account_email = AccountEmail::new(account.revision.email.clone());
    let recipient = RecipientPattern::Account {
        account: account_email.clone(),
    };
    let owner = AccountOwnerPattern::Account {
        account: account_email.clone(),
    };
    let effective_surface = EffectiveSurface::from_grants(
        &[
            PermissionPattern::Account(ClassPermissionPattern {
                verb: None,
                owner: owner.clone(),
                recipient: recipient.clone(),
                resource: AccountResourcePattern,
            }),
            PermissionPattern::AccountUsage(ClassPermissionPattern {
                verb: None,
                owner,
                recipient: recipient.clone(),
                resource: AccountUsageResourcePattern,
            }),
        ],
        &[],
        &[],
        &[],
        &recipient,
    )
    .unwrap();
    let auth = AuthCtx::User(UserAuthCtx {
        account_id,
        account_email,
        account_plan_id: PlanId(plan.plan_id),
        account_roles: BTreeSet::new(),
        effective_surface,
        delegation_surface: None,
        authenticated_by: None,
    });
    let overrides = AccountResourceOverrideService::new(
        deps.account_resource_override_repo.clone(),
        deps.account_service(),
    );
    let usage = deps.account_usage_service();
    let memory = overrides
        .set_max_memory_per_worker(account_id, 150, &auth)
        .await
        .unwrap();
    assert_eq!(
        memory,
        usage
            .get_resource_policy(account_id, &auth)
            .await
            .unwrap()
            .max_memory_per_agent
    );
    assert_eq!(memory.active_admin_grant.as_ref().unwrap().value, 300);
    assert_eq!(
        memory.override_value,
        Some(ResourceLimitValue::from_memory_value(150))
    );
    let memory = overrides
        .clear_max_memory_per_worker(account_id, &auth)
        .await
        .unwrap();
    assert_eq!(
        memory,
        usage
            .get_resource_policy(account_id, &auth)
            .await
            .unwrap()
            .max_memory_per_agent
    );
    assert!(memory.override_value.is_none());
    assert_eq!(memory.active_admin_grant.as_ref().unwrap().value, 300);
    let storage = overrides
        .set_max_disk_space_per_worker(account_id, 150, &auth)
        .await
        .unwrap();
    assert_eq!(
        storage,
        usage
            .get_resource_policy(account_id, &auth)
            .await
            .unwrap()
            .max_storage_per_agent
    );
    assert_eq!(storage.active_admin_grant.as_ref().unwrap().value, 300);
    assert_eq!(
        storage.override_value,
        Some(ResourceLimitValue::from_storage_value(150))
    );
    let storage = overrides
        .clear_max_disk_space_per_worker(account_id, &auth)
        .await
        .unwrap();
    assert_eq!(
        storage,
        usage
            .get_resource_policy(account_id, &auth)
            .await
            .unwrap()
            .max_storage_per_agent
    );
    assert!(storage.override_value.is_none());
    assert_eq!(storage.active_admin_grant.as_ref().unwrap().value, 300);

    // A preserved owner setting may overtake a grant without clearing that grant.
    plan.max_memory_per_worker_ceiling = 400.into();
    plan.max_disk_space_per_worker_ceiling = 400.into();
    deps.plan_repo.create_or_update(plan).await.unwrap();
    let memory = overrides
        .set_max_memory_per_worker(account_id, 350, &auth)
        .await
        .unwrap();
    let storage = overrides
        .set_max_disk_space_per_worker(account_id, 350, &auth)
        .await
        .unwrap();
    assert_eq!(memory.effective_value, finite_limit(350));
    assert_eq!(storage.effective_value, finite_storage_limit(350));
    assert_eq!(memory.active_admin_grant.as_ref().unwrap().value, 300);
    assert_eq!(storage.active_admin_grant.as_ref().unwrap().value, 300);
    let policy = usage.get_resource_policy(account_id, &auth).await.unwrap();
    assert_eq!(memory, policy.max_memory_per_agent);
    assert_eq!(storage, policy.max_storage_per_agent);
    let resolved = deps
        .account_usage_repo
        .get(account_id.0, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.max_memory_per_worker_value, 350);
    assert_eq!(resolved.max_disk_space_per_worker_value, 350);
    let memory = overrides
        .clear_max_memory_per_worker(account_id, &auth)
        .await
        .unwrap();
    let storage = overrides
        .clear_max_disk_space_per_worker(account_id, &auth)
        .await
        .unwrap();
    assert_eq!(memory.effective_value, finite_limit(300));
    assert_eq!(storage.effective_value, finite_storage_limit(300));
    assert!(memory.override_value.is_none() && storage.override_value.is_none());
}

pub async fn test_replacing_admin_grant_must_raise_current_grant(deps: &Deps) {
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let mut plan = assign_grant_test_plan(deps, &account).await;
    let dimension = AccountResourceOverrideDimension::MonthlyComputeGcu;

    deps.account_resource_override_repo
        .set_admin_grant(
            account_id,
            dimension,
            5,
            AdminResourceGrantReason::Support,
            None,
            account_id,
        )
        .await
        .unwrap();

    for value in [4, 5] {
        assert!(matches!(
            deps.account_resource_override_repo
                .set_admin_grant(
                    account_id,
                    dimension,
                    value,
                    AdminResourceGrantReason::Support,
                    None,
                    account_id,
                )
                .await,
            Err(AdminResourceGrantRepoError::DoesNotIncreaseResolvedValue {
                value: rejected,
                current: 5,
            }) if rejected == value
        ));
    }

    let active = deps
        .account_resource_override_repo
        .get_active_admin_grants(account_id, &SqlDateTime::now())
        .await
        .unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].value, 5);
    assert_eq!(
        deps.account_resource_override_repo
            .get_admin_grant_events(account_id)
            .await
            .unwrap()
            .len(),
        1
    );

    let change = deps
        .account_resource_override_repo
        .set_admin_grant(
            account_id,
            dimension,
            6,
            AdminResourceGrantReason::Support,
            None,
            account_id,
        )
        .await
        .unwrap();
    assert_eq!(
        (change.old_value, change.new_value),
        (5, finite_change_value(6))
    );
    plan.monthly_compute_gcu = 10.into();
    deps.plan_repo.create_or_update(plan).await.unwrap();
    for value in [7, 10] {
        assert!(
            matches!(deps.account_resource_override_repo.set_admin_grant(
            account_id, dimension, value, AdminResourceGrantReason::Support, None, account_id,
        ).await, Err(AdminResourceGrantRepoError::DoesNotIncreaseResolvedValue { value: rejected, current: 10 }) if rejected == value)
        );
    }
    let change = deps
        .account_resource_override_repo
        .set_admin_grant(
            account_id,
            dimension,
            11,
            AdminResourceGrantReason::Support,
            None,
            account_id,
        )
        .await
        .unwrap();
    // The audit retains the previous grant value, while validation uses current entitlement.
    assert_eq!(
        (change.old_value, change.new_value),
        (6, finite_change_value(11))
    );
}

pub async fn test_admin_resource_grant_expiry_is_immediate_and_cleanup_is_idempotent(deps: &Deps) {
    let _cleanup_guard = ADMIN_GRANT_CLEANUP_TEST_LOCK.lock().await;
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let mut grant_plan = assign_grant_test_plan(deps, &account).await;
    grant_plan.max_memory_per_worker = 4000.into();
    grant_plan.max_memory_per_worker_ceiling = 10_000.into();
    grant_plan.max_memory_per_worker_user_configurable = true;
    deps.plan_repo
        .create_or_update(grant_plan.clone())
        .await
        .unwrap();
    deps.account_resource_override_repo
        .set_user_override(
            account_id,
            AccountResourceOverrideDimension::MaxMemoryPerWorker,
            5000,
            account_id,
        )
        .await
        .unwrap();

    let expires_at = SqlDateTime::new(Timestamp::now() + jiff::SignedDuration::from_hours(1));
    let granted = deps
        .account_resource_override_repo
        .set_admin_grant(
            account_id,
            AccountResourceOverrideDimension::MaxMemoryPerWorker,
            7000,
            AdminResourceGrantReason::Promotional,
            Some(expires_at.clone()),
            account_id,
        )
        .await
        .unwrap();
    deps.account_resource_override_repo
        .set_user_override(
            account_id,
            AccountResourceOverrideDimension::MaxMemoryPerWorker,
            6000,
            account_id,
        )
        .await
        .unwrap();

    let cleanup_at = SqlDateTime::new(Timestamp::now() + jiff::SignedDuration::from_hours(2));
    assert!(
        deps.account_resource_override_repo
            .get_active_admin_grants(account_id, &cleanup_at)
            .await
            .unwrap()
            .is_empty()
    );
    let usage = deps
        .account_usage_repo
        .get_with_active_overrides_at(account_id, &SqlDateTime::now(), &cleanup_at)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        usage.max_memory_per_worker.override_value,
        Some(finite_limit(6000))
    );
    assert_eq!(
        usage.max_memory_per_worker.effective_value,
        finite_limit(6000)
    );

    assert_eq!(
        deps.account_resource_override_repo
            .cleanup_expired_admin_grants(cleanup_at.clone())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        deps.account_resource_override_repo
            .cleanup_expired_admin_grants(cleanup_at.clone())
            .await
            .unwrap(),
        0
    );
    let events = deps
        .account_resource_override_repo
        .get_admin_grant_events(account_id)
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].account_id, AccountId(account_id));
    assert_eq!(
        events[0].dimension,
        AdminResourceGrantDimension::MaxMemoryPerAgent
    );
    assert_eq!(
        events[0].event_type,
        AdminResourceGrantEventType::OverrideGranted
    );
    assert_eq!(events[0].reason, AdminResourceGrantReason::Promotional);
    assert_eq!(events[0].actor_account_id, AccountId(account_id));
    assert_eq!(
        events[0].changed_at.as_microsecond(),
        granted.changed_at.as_microsecond()
    );
    assert_eq!(events[0].old_value, 5000);
    assert_eq!(events[0].new_value, finite_change_value(7000));
    assert_eq!(
        events[0].expires_at.map(|value| value.as_microsecond()),
        Some(expires_at.as_utc().as_microsecond())
    );
    assert_eq!(
        events[1].event_type,
        AdminResourceGrantEventType::OverrideExpired
    );
    assert_eq!(events[1].reason, AdminResourceGrantReason::Promotional);
    assert_eq!(events[1].old_value, 7000);
    assert_eq!(events[1].new_value, finite_change_value(6000));
    assert_eq!(events[1].actor_account_id, AccountId::SYSTEM);
    assert_eq!(
        events[1].changed_at.as_microsecond(),
        cleanup_at.as_utc().as_microsecond()
    );
    assert_eq!(
        events[1].expires_at.map(|value| value.as_microsecond()),
        Some(expires_at.as_utc().as_microsecond())
    );

    assert!(matches!(
        deps.account_resource_override_repo
            .set_admin_grant(
                account_id,
                AccountResourceOverrideDimension::MonthlyComputeGcu,
                3,
                AdminResourceGrantReason::Promotional,
                None,
                account_id,
            )
            .await,
        Err(AdminResourceGrantRepoError::PromotionalExpiryRequired)
    ));

    grant_plan.max_disk_space_per_worker_enabled = false;
    deps.plan_repo.create_or_update(grant_plan).await.unwrap();
    assert!(matches!(
        deps.account_resource_override_repo
            .set_admin_grant(
                account_id,
                AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
                2_000_000_000,
                AdminResourceGrantReason::Support,
                None,
                account_id,
            )
            .await,
        Err(AdminResourceGrantRepoError::FeatureDisabled)
    ));
}

pub async fn test_replacing_expired_admin_grant_records_expiry_before_new_grant(deps: &Deps) {
    let _cleanup_guard = ADMIN_GRANT_CLEANUP_TEST_LOCK.lock().await;
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    assign_grant_test_plan(deps, &account).await;
    let mut exhausted_usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    exhausted_usage.add_change(
        UsageType::MonthlyGasLimit,
        i64::try_from(2 * FUEL_PER_GCU).unwrap(),
    );
    deps.account_usage_repo.add(&exhausted_usage).await.unwrap();
    let expires_at = SqlDateTime::new(Timestamp::now() + jiff::SignedDuration::from_secs(1));
    let just_before_expiry =
        SqlDateTime::new(expires_at.as_utc().to_owned() - jiff::SignedDuration::from_micros(1));

    let granted = deps
        .account_resource_override_repo
        .set_admin_grant(
            account_id,
            AccountResourceOverrideDimension::MonthlyComputeGcu,
            3,
            AdminResourceGrantReason::Support,
            Some(expires_at.clone()),
            account_id,
        )
        .await
        .unwrap();
    let granted_at = SqlDateTime::new(granted.changed_at);
    let before_expiry = deps
        .account_usage_repo
        .get_with_active_overrides_at(account_id, &granted_at, &just_before_expiry)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        before_expiry.admin_grant_values.monthly_compute_gcu,
        Some(3)
    );
    assert_eq!(
        before_expiry
            .resource_limits(
                golem_service_base::clients::registry::ResourceUsageMetering::all_enabled()
            )
            .unwrap()
            .monthly_policy
            .available_fuel,
        FUEL_PER_GCU
    );
    assert_eq!(before_expiry.admin_grants.len(), 1);
    assert_eq!(before_expiry.admin_grants[0].value, 3);
    assert_eq!(
        before_expiry.admin_grants[0].dimension,
        AdminResourceGrantDimension::MonthlyComputeGcu
    );
    assert_eq!(
        before_expiry.admin_grants[0].reason,
        AdminResourceGrantReason::Support
    );
    assert_eq!(
        before_expiry.admin_grants[0].actor_account_id,
        AccountId(account_id)
    );
    assert_eq!(
        before_expiry.admin_grants[0].granted_at.as_microsecond(),
        granted_at.as_utc().as_microsecond()
    );
    assert_eq!(
        before_expiry.admin_grants[0]
            .expires_at
            .map(|value| value.as_microsecond()),
        Some(expires_at.as_utc().as_microsecond())
    );

    let after_expiry = deps
        .account_usage_repo
        .get_with_active_overrides_at(account_id, &granted_at, &expires_at)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_expiry.admin_grant_values.monthly_compute_gcu, None);
    assert!(after_expiry.admin_grants.is_empty());
    assert_eq!(
        after_expiry
            .resource_limits(
                golem_service_base::clients::registry::ResourceUsageMetering::all_enabled()
            )
            .unwrap()
            .monthly_policy
            .available_fuel,
        0
    );

    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let replacement = deps
        .account_resource_override_repo
        .set_admin_grant(
            account_id,
            AccountResourceOverrideDimension::MonthlyComputeGcu,
            4,
            AdminResourceGrantReason::Support,
            None,
            account_id,
        )
        .await
        .unwrap();
    assert_eq!(replacement.old_value, 2);
    assert_eq!(replacement.new_value, finite_change_value(4));

    let events = deps
        .account_resource_override_repo
        .get_admin_grant_events(account_id)
        .await
        .unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(
        events
            .iter()
            .map(|event| event.event_type)
            .collect::<Vec<_>>(),
        vec![
            AdminResourceGrantEventType::OverrideGranted,
            AdminResourceGrantEventType::OverrideExpired,
            AdminResourceGrantEventType::OverrideGranted,
        ]
    );
    assert_eq!(
        (events[0].old_value, events[0].new_value),
        (2, finite_change_value(3))
    );
    assert_eq!(
        (events[1].old_value, events[1].new_value),
        (3, finite_change_value(2))
    );
    assert_eq!(
        (events[2].old_value, events[2].new_value),
        (2, finite_change_value(4))
    );
    assert_eq!(events[1].actor_account_id, AccountId::SYSTEM);
    assert_eq!(
        events[1].changed_at.as_microsecond(),
        replacement.changed_at.as_microsecond()
    );
    assert_eq!(
        events[1].expires_at.map(|value| value.as_microsecond()),
        Some(expires_at.as_utc().as_microsecond())
    );
    assert_eq!(
        deps.account_resource_override_repo
            .cleanup_expired_admin_grants(SqlDateTime::new(
                Timestamp::now() + jiff::SignedDuration::from_hours(3),
            ))
            .await
            .unwrap(),
        0
    );
}

pub async fn test_admin_grant_operations_observe_time_after_locks(deps: &Deps) {
    let _cleanup_guard = ADMIN_GRANT_CLEANUP_TEST_LOCK.lock().await;
    let TestDb::Postgres(pool) = &deps.test_db else {
        panic!("this race depends on PostgreSQL row-lock semantics");
    };
    let pool = pool.clone();
    let replacement_account = deps.create_account().await;
    let plan = assign_grant_test_plan(deps, &replacement_account).await;
    let clear_account = deps.create_account().await;
    deps.account_service()
        .set_plan(
            AccountId(clear_account.revision.account_id),
            AccountSetPlan {
                current_revision: AccountRevision::INITIAL,
                plan: PlanId(plan.plan_id),
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let replacement_account_id = replacement_account.revision.account_id;
    let clear_account_id = clear_account.revision.account_id;
    let dimension = AccountResourceOverrideDimension::MonthlyComputeGcu;
    let expires_at = SqlDateTime::new(Timestamp::now() + jiff::SignedDuration::from_secs(2));
    for account_id in [replacement_account_id, clear_account_id] {
        deps.account_resource_override_repo
            .set_admin_grant(
                account_id,
                dimension,
                5,
                AdminResourceGrantReason::Support,
                Some(expires_at.clone()),
                account_id,
            )
            .await
            .unwrap();
    }

    let mut blocker = pool
        .with_rw("test", "block_admin_grant_operations_across_expiry")
        .begin()
        .await
        .unwrap();
    blocker
        .execute(
            sqlx::query("SELECT plan_id FROM plans WHERE plan_id = $1 FOR UPDATE")
                .bind(plan.plan_id),
        )
        .await
        .unwrap();

    let replacement_task = tokio::spawn({
        let repo = deps.account_resource_override_repo.clone();
        async move {
            repo.set_admin_grant(
                replacement_account_id,
                dimension,
                4,
                AdminResourceGrantReason::Support,
                None,
                replacement_account_id,
            )
            .await
        }
    });
    let clear_task = tokio::spawn({
        let repo = deps.account_resource_override_repo.clone();
        async move {
            repo.clear_admin_grant(clear_account_id, dimension, clear_account_id)
                .await
        }
    });
    wait_for_postgres_locks(&pool, "FROM plans", 2).await;
    let remaining: std::time::Duration = expires_at
        .as_utc()
        .duration_since(Timestamp::now())
        .try_into()
        .expect("grant expired before both operations reached the Plan lock");
    tokio::time::sleep(remaining + std::time::Duration::from_millis(50)).await;
    blocker.commit().await.unwrap();

    let replacement = tokio::time::timeout(std::time::Duration::from_secs(5), replacement_task)
        .await
        .expect("admin grant replacement remained blocked")
        .unwrap()
        .unwrap();
    assert_eq!(
        (replacement.old_value, replacement.new_value),
        (2, finite_change_value(4))
    );
    assert!(replacement.changed_at >= *expires_at.as_utc());
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(5), clear_task)
            .await
            .expect("admin grant clear remained blocked")
            .unwrap(),
        Err(AdminResourceGrantRepoError::GrantNotFound)
    ));

    let replacement_events = deps
        .account_resource_override_repo
        .get_admin_grant_events(replacement_account_id)
        .await
        .unwrap();
    assert_eq!(
        replacement_events
            .iter()
            .map(|event| event.event_type)
            .collect::<Vec<_>>(),
        vec![
            AdminResourceGrantEventType::OverrideGranted,
            AdminResourceGrantEventType::OverrideExpired,
            AdminResourceGrantEventType::OverrideGranted,
        ]
    );
    assert_eq!(
        deps.account_resource_override_repo
            .cleanup_expired_admin_grants(SqlDateTime::now())
            .await
            .unwrap(),
        1
    );
    let clear_events = deps
        .account_resource_override_repo
        .get_admin_grant_events(clear_account_id)
        .await
        .unwrap();
    assert_eq!(
        clear_events
            .iter()
            .map(|event| event.event_type)
            .collect::<Vec<_>>(),
        vec![
            AdminResourceGrantEventType::OverrideGranted,
            AdminResourceGrantEventType::OverrideExpired,
        ]
    );
}

pub async fn test_cleanup_removes_expired_admin_grant_for_soft_deleted_account(deps: &Deps) {
    let _cleanup_guard = ADMIN_GRANT_CLEANUP_TEST_LOCK.lock().await;
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let mut plan = assign_grant_test_plan(deps, &account).await;
    let expires_at = SqlDateTime::new(Timestamp::now() + jiff::SignedDuration::from_hours(1));
    let cleanup_at = SqlDateTime::new(Timestamp::now() + jiff::SignedDuration::from_hours(2));
    deps.account_resource_override_repo
        .set_admin_grant(
            account_id,
            AccountResourceOverrideDimension::MonthlyComputeGcu,
            3,
            AdminResourceGrantReason::Support,
            Some(expires_at.clone()),
            account_id,
        )
        .await
        .unwrap();
    deps.account_resource_override_repo
        .set_admin_grant(
            account_id,
            AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
            2_000_000_000,
            AdminResourceGrantReason::Support,
            Some(expires_at.clone()),
            account_id,
        )
        .await
        .unwrap();
    let current_account = deps
        .account_repo
        .get_by_id(account_id)
        .await
        .unwrap()
        .unwrap();
    let _ = deps
        .account_repo
        .delete(AccountRevisionRecord {
            revision_id: current_account.revision.revision_id + 1,
            ..current_account.revision
        })
        .await
        .unwrap();
    plan.max_disk_space_per_worker_enabled = false;
    deps.plan_repo.create_or_update(plan).await.unwrap();

    assert_eq!(
        deps.account_resource_override_repo
            .cleanup_expired_admin_grants(cleanup_at.clone())
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        deps.account_resource_override_repo
            .cleanup_expired_admin_grants(cleanup_at.clone())
            .await
            .unwrap(),
        0
    );
    let events = deps
        .account_resource_override_repo
        .get_admin_grant_events(account_id)
        .await
        .unwrap();
    assert_eq!(events.len(), 4);
    let monthly_expiry = events
        .iter()
        .find(|event| {
            event.dimension == AdminResourceGrantDimension::MonthlyComputeGcu
                && event.event_type == AdminResourceGrantEventType::OverrideExpired
        })
        .unwrap();
    assert_eq!(
        (monthly_expiry.old_value, monthly_expiry.new_value),
        (3, finite_change_value(2))
    );
    assert_eq!(monthly_expiry.actor_account_id, AccountId::SYSTEM);
    assert_eq!(
        monthly_expiry.changed_at.as_microsecond(),
        cleanup_at.as_utc().as_microsecond()
    );
    assert_eq!(
        monthly_expiry
            .expires_at
            .map(|value| value.as_microsecond()),
        Some(expires_at.as_utc().as_microsecond())
    );
    let storage_expiry = events
        .iter()
        .find(|event| {
            event.dimension == AdminResourceGrantDimension::MaxStoragePerAgent
                && event.event_type == AdminResourceGrantEventType::OverrideExpired
        })
        .unwrap();
    assert_eq!(
        (storage_expiry.old_value, storage_expiry.new_value),
        (
            2_000_000_000,
            AdminResourceGrantChangeValue::Disabled(DisabledResourceLimit {
                reason: StorageLimitDisabledReason::ManagedFilesystemUnavailable,
            }),
        )
    );
}

pub async fn test_plan_update_preserves_active_grants(deps: &Deps) {
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let mut plan = deps
        .plan_repo
        .get_by_id(account.revision.plan_id)
        .await
        .unwrap()
        .unwrap();
    plan.plan_id = new_repo_uuid();
    plan.name = format!("GRANT_PLAN_UPDATE_{}", plan.plan_id);
    plan.monthly_compute_gcu = 2.into();
    plan.max_memory_per_worker = 100.into();
    plan.max_memory_per_worker_ceiling = 1000.into();
    plan.max_memory_per_worker_user_configurable = true;
    plan.max_disk_space_per_worker_enabled = true;
    plan.max_disk_space_per_worker = 100.into();
    plan.max_disk_space_per_worker_ceiling = 1000.into();
    plan.max_disk_space_per_worker_user_configurable = true;
    deps.plan_repo.create_or_update(plan.clone()).await.unwrap();
    deps.account_service()
        .set_plan(
            AccountId(account_id),
            AccountSetPlan {
                current_revision: AccountRevision::INITIAL,
                plan: PlanId(plan.plan_id),
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();

    for dimension in [
        AccountResourceOverrideDimension::MaxMemoryPerWorker,
        AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
    ] {
        deps.account_resource_override_repo
            .set_user_override(account_id, dimension, 200, account_id)
            .await
            .unwrap();
    }

    let expires_at = SqlDateTime::new(Timestamp::now() + jiff::SignedDuration::from_hours(24));
    for (dimension, value) in [
        (AccountResourceOverrideDimension::MonthlyComputeGcu, 3),
        (
            AccountResourceOverrideDimension::MonthlyMemoryGbSeconds,
            7000,
        ),
        (AccountResourceOverrideDimension::MaxMemoryPerWorker, 300),
        (AccountResourceOverrideDimension::MaxDiskSpacePerWorker, 300),
    ] {
        deps.account_resource_override_repo
            .set_admin_grant(
                account_id,
                dimension,
                value,
                AdminResourceGrantReason::Support,
                Some(expires_at.clone()),
                account_id,
            )
            .await
            .unwrap();
    }

    let mut current_usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    current_usage.metering = Some(ResourceUsageMetering::all_enabled());
    deps.account_usage_repo.add(&current_usage).await.unwrap();

    plan.monthly_compute_gcu = 4.into();
    plan.max_memory_per_worker = 400.into();
    plan.max_disk_space_per_worker_enabled = false;
    deps.plan_repo.create_or_update(plan.clone()).await.unwrap();

    let active = deps
        .account_resource_override_repo
        .get_active_admin_grants(account_id, &SqlDateTime::now())
        .await
        .unwrap();
    assert_eq!(active.len(), 4);

    let events = deps
        .account_resource_override_repo
        .get_admin_grant_events(account_id)
        .await
        .unwrap();
    assert_eq!(events.len(), 4);
    assert!(
        events
            .iter()
            .all(|event| event.event_type == AdminResourceGrantEventType::OverrideGranted)
    );
    let disabled_usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        disabled_usage.storage_limit.effective_value,
        StorageResourceLimitValue::Disabled(_)
    ));
    let policy = deps
        .account_usage_service()
        .get_resource_policy(AccountId(account_id), &AuthCtx::System)
        .await
        .unwrap();
    assert_eq!(policy.monthly.compute_gcu.plan_amount, Some(4));
    assert_eq!(policy.monthly.compute_gcu.resolved_monthly_amount, Some(4));
    assert!(policy.monthly.compute_gcu.active_admin_grant.is_some());
    assert_eq!(
        policy.max_memory_per_agent.effective_value,
        finite_limit(400)
    );
    assert_eq!(disabled_usage.max_memory_per_worker_value, 400);
    assert_eq!(disabled_usage.monthly_plan_amounts().compute_gcu, 4);

    plan.monthly_compute_gcu = 2.into();
    plan.max_memory_per_worker = 100.into();
    plan.max_disk_space_per_worker_enabled = true;
    deps.plan_repo.create_or_update(plan).await.unwrap();
    let active = deps
        .account_resource_override_repo
        .get_active_admin_grants(account_id, &SqlDateTime::now())
        .await
        .unwrap();
    assert_eq!(active.len(), 4);
    let policy = deps
        .account_usage_service()
        .get_resource_policy(AccountId(account_id), &AuthCtx::System)
        .await
        .unwrap();
    assert_eq!(policy.monthly.compute_gcu.plan_amount, Some(2));
    assert_eq!(policy.monthly.compute_gcu.resolved_monthly_amount, Some(3));
    assert_eq!(
        policy.max_memory_per_agent.effective_value,
        finite_limit(400)
    );
    assert_eq!(
        policy.max_memory_per_agent.override_value,
        Some(finite_limit(400))
    );
    assert_eq!(
        policy.max_storage_per_agent.effective_value,
        finite_storage_limit(300)
    );
}

pub async fn test_account_plan_change_preserves_active_grants(deps: &Deps) {
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let mut source = deps
        .plan_repo
        .get_by_id(account.revision.plan_id)
        .await
        .unwrap()
        .unwrap();
    source.plan_id = new_repo_uuid();
    source.name = format!("GRANT_RECONCILIATION_SOURCE_{}", source.plan_id);
    source.monthly_compute_gcu = 2.into();
    source.max_memory_per_worker = 4000.into();
    source.max_memory_per_worker_ceiling = 10_000.into();
    deps.plan_repo
        .create_or_update(source.clone())
        .await
        .unwrap();
    let source_assignment = deps
        .account_service()
        .set_plan(
            AccountId(account_id),
            AccountSetPlan {
                current_revision: AccountRevision::INITIAL,
                plan: PlanId(source.plan_id),
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let mut destination = source;
    destination.plan_id = new_repo_uuid();
    destination.name = format!("GRANT_RECONCILIATION_PLAN_{}", destination.plan_id);
    destination.monthly_compute_gcu = 4.into();
    destination.max_memory_per_worker = 6000.into();
    deps.plan_repo
        .create_or_update(destination.clone())
        .await
        .unwrap();

    for (dimension, value) in [
        (AccountResourceOverrideDimension::MonthlyComputeGcu, 3),
        (AccountResourceOverrideDimension::MaxMemoryPerWorker, 5000),
    ] {
        deps.account_resource_override_repo
            .set_admin_grant(
                account_id,
                dimension,
                value,
                AdminResourceGrantReason::Support,
                None,
                account_id,
            )
            .await
            .unwrap();
    }

    let mut current_usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    current_usage.metering = Some(ResourceUsageMetering::all_enabled());
    deps.account_usage_repo.add(&current_usage).await.unwrap();

    deps.account_service()
        .set_plan(
            AccountId(account_id),
            AccountSetPlan {
                current_revision: source_assignment.revision,
                plan: PlanId(destination.plan_id),
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();

    assert_eq!(
        deps.account_resource_override_repo
            .get_active_admin_grants(account_id, &SqlDateTime::now())
            .await
            .unwrap()
            .len(),
        2
    );
    let events = deps
        .account_resource_override_repo
        .get_admin_grant_events(account_id)
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    assert!(
        events
            .iter()
            .all(|event| event.event_type == AdminResourceGrantEventType::OverrideGranted)
    );
    let policy = deps
        .account_usage_service()
        .get_resource_policy(AccountId(account_id), &AuthCtx::System)
        .await
        .unwrap();
    assert_eq!(policy.monthly.compute_gcu.plan_amount, Some(4));
    assert_eq!(policy.monthly.compute_gcu.resolved_monthly_amount, Some(4));
    assert_eq!(
        policy.max_memory_per_agent.effective_value,
        finite_limit(6000)
    );

    destination.monthly_compute_gcu = 2.into();
    destination.max_memory_per_worker = 4000.into();
    deps.plan_repo.create_or_update(destination).await.unwrap();
    assert_eq!(
        deps.account_resource_override_repo
            .get_active_admin_grants(account_id, &SqlDateTime::now())
            .await
            .unwrap()
            .len(),
        2
    );
    let policy = deps
        .account_usage_service()
        .get_resource_policy(AccountId(account_id), &AuthCtx::System)
        .await
        .unwrap();
    assert_eq!(policy.monthly.compute_gcu.plan_amount, Some(2));
    assert_eq!(policy.monthly.compute_gcu.resolved_monthly_amount, Some(3));
    assert_eq!(
        policy.max_memory_per_agent.effective_value,
        finite_limit(5000)
    );
}

pub async fn test_self_service_clear_serializes_with_account_plan_change(deps: &Deps) {
    let TestDb::Postgres(pool) = &deps.test_db else {
        panic!("this race depends on PostgreSQL row-lock semantics");
    };
    let pool = pool.clone();
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    deps.account_resource_override_repo
        .upsert(AccountResourceOverrideRecord {
            account_id,
            dimension: AccountResourceOverrideDimension::MaxMemoryPerWorker,
            source: AccountResourceOverrideSource::SelfService,
            override_value: 5000.into(),
            reason: AccountResourceOverrideReason::UserSelfServe,
            expires_at: None,
            created_by: account_id,
            created_at: SqlDateTime::now(),
        })
        .await
        .unwrap();

    let mut destination = deps
        .plan_repo
        .get_by_id(account.revision.plan_id)
        .await
        .unwrap()
        .unwrap();
    destination.plan_id = new_repo_uuid();
    destination.name = format!("CLEAR_SERIALIZATION_PLAN_{}", destination.plan_id);
    deps.plan_repo
        .create_or_update(destination.clone())
        .await
        .unwrap();

    let mut blocker = pool
        .with_rw("test", "block_clear_account_plan_change")
        .begin()
        .await
        .unwrap();
    blocker
        .execute(
            sqlx::query("SELECT plan_id FROM plans WHERE plan_id = $1 FOR UPDATE")
                .bind(destination.plan_id),
        )
        .await
        .unwrap();

    let plan_change_task = tokio::spawn({
        let account_service = deps.account_service();
        async move {
            account_service
                .set_plan(
                    AccountId(account_id),
                    AccountSetPlan {
                        current_revision: AccountRevision::INITIAL,
                        plan: PlanId(destination.plan_id),
                    },
                    &AuthCtx::System,
                )
                .await
        }
    });
    wait_for_postgres_lock(&pool, "FROM plans").await;

    let clear_task = tokio::spawn({
        let repo = deps.account_resource_override_repo.clone();
        async move {
            repo.delete(
                account_id,
                AccountResourceOverrideDimension::MaxMemoryPerWorker,
            )
            .await
        }
    });
    wait_for_postgres_lock(&pool, "account_revisions.plan_id").await;
    assert!(!clear_task.is_finished());
    blocker.commit().await.unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(5), plan_change_task)
        .await
        .expect("account Plan change remained blocked")
        .unwrap()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), clear_task)
        .await
        .expect("self-service clear remained blocked")
        .unwrap()
        .unwrap();
    assert_eq!(
        deps.account_resource_override_repo
            .get_active_value(
                account_id,
                AccountResourceOverrideDimension::MaxMemoryPerWorker,
                &SqlDateTime::now(),
            )
            .await
            .unwrap(),
        None
    );
}

pub async fn test_multi_account_expiry_cleanup_uses_deadlock_safe_lock_order(deps: &Deps) {
    let _cleanup_guard = ADMIN_GRANT_CLEANUP_TEST_LOCK.lock().await;
    let TestDb::Postgres(pool) = &deps.test_db else {
        panic!("this race depends on PostgreSQL row-lock semantics");
    };
    let pool = pool.clone();
    let mut account_ids = vec![
        deps.create_account().await.revision.account_id,
        deps.create_account().await.revision.account_id,
    ];
    account_ids.sort_unstable();
    let granted_at = SqlDateTime::now();
    let expires_at =
        SqlDateTime::new(granted_at.as_utc().to_owned() + jiff::SignedDuration::from_hours(1));
    let cleanup_at =
        SqlDateTime::new(granted_at.as_utc().to_owned() + jiff::SignedDuration::from_hours(2));
    for account_id in &account_ids {
        deps.account_resource_override_repo
            .upsert(AccountResourceOverrideRecord {
                account_id: *account_id,
                dimension: AccountResourceOverrideDimension::MonthlyComputeGcu,
                source: AccountResourceOverrideSource::AdminGrant,
                override_value: 3.into(),
                reason: AccountResourceOverrideReason::Support,
                expires_at: Some(expires_at.clone()),
                created_by: *account_id,
                created_at: granted_at.clone(),
            })
            .await
            .unwrap();
    }

    let mut blocker = pool
        .with_rw("test", "block_second_expired_grant_account")
        .begin()
        .await
        .unwrap();
    blocker
        .execute(
            sqlx::query("SELECT account_id FROM accounts WHERE account_id = $1 FOR UPDATE")
                .bind(account_ids[1]),
        )
        .await
        .unwrap();

    let cleanup_task = tokio::spawn({
        let repo = deps.account_resource_override_repo.clone();
        async move { repo.cleanup_expired_admin_grants(cleanup_at).await }
    });
    wait_for_postgres_lock(&pool, "account_revisions.plan_id").await;

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        blocker.execute(
            sqlx::query("SELECT plan_id FROM plans WHERE plan_id = $1 FOR UPDATE")
                .bind(deps.test_plan_id()),
        ),
    )
    .await
    .expect("Plan lock was blocked by cleanup")
    .unwrap();
    blocker.commit().await.unwrap();

    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), cleanup_task)
            .await
            .expect("cleanup remained blocked")
            .unwrap()
            .unwrap(),
        2
    );
}

pub async fn test_admin_grant_cleanup_rejects_zero_interval(deps: &Deps) {
    let error = deps
        .account_resource_override_repo
        .run_admin_grant_cleanup_loop(std::time::Duration::ZERO)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Admin resource grant cleanup interval must be greater than zero"
    );
}

pub async fn test_storage_limit_discards_out_of_range_override_after_plan_update(deps: &Deps) {
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let mut plan = deps
        .plan_repo
        .get_by_id(account.revision.plan_id)
        .await
        .unwrap()
        .unwrap();

    deps.account_resource_override_repo
        .upsert(AccountResourceOverrideRecord {
            account_id,
            dimension: AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
            source: AccountResourceOverrideSource::SelfService,
            override_value: 2000.into(),
            reason: AccountResourceOverrideReason::UserSelfServe,
            expires_at: None,
            created_by: account_id,
            created_at: SqlDateTime::now(),
        })
        .await
        .unwrap();

    plan.max_disk_space_per_worker = 500.into();
    plan.max_disk_space_per_worker_ceiling = 1000.into();
    plan.max_disk_space_per_worker_user_configurable = false;
    deps.plan_repo.create_or_update(plan).await.unwrap();

    let usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(usage.storage_limit.plan_default, finite_limit(500));
    assert_eq!(usage.storage_limit.override_value, None);
    assert_eq!(usage.storage_limit.ceiling, finite_limit(1000));
    assert_eq!(
        usage.storage_limit.effective_value,
        finite_storage_limit(500)
    );
    assert_eq!(usage.plan.max_disk_space_per_worker.get(), 500);
    assert_eq!(
        usage
            .resource_limits(
                golem_service_base::clients::registry::ResourceUsageMetering::all_enabled()
            )
            .unwrap()
            .max_disk_space_per_worker,
        500
    );

    deps.account_resource_override_repo
        .delete(
            account_id,
            AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
        )
        .await
        .unwrap();
    let storage_limit = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap()
        .storage_limit;
    assert_eq!(storage_limit.override_value, None);
    assert_eq!(storage_limit.effective_value, finite_storage_limit(500));

    let mut plan = deps
        .plan_repo
        .get_by_id(account.revision.plan_id)
        .await
        .unwrap()
        .unwrap();
    plan.max_disk_space_per_worker_enabled = false;
    deps.plan_repo.create_or_update(plan).await.unwrap();

    let usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        usage.storage_limit.effective_value,
        StorageResourceLimitValue::Disabled(_)
    ));
    assert_eq!(
        usage
            .resource_limits(
                golem_service_base::clients::registry::ResourceUsageMetering::all_enabled()
            )
            .unwrap()
            .max_disk_space_per_worker,
        golem_common::model::account_usage::EFFECTIVELY_UNLIMITED_STORAGE_LIMIT
    );
}

pub async fn test_plan_reseed_deletes_nonconfigurable_overrides_before_reenable(deps: &Deps) {
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let mut plan = RegistryServiceConfig::default()
        .initial_plans
        .remove("default")
        .unwrap();
    plan.plan_id = PlanId(account.revision.plan_id);
    plan.max_memory_per_agent = 100;
    plan.max_memory_per_agent_ceiling = 200;
    plan.max_memory_per_agent_user_configurable = true;
    plan.max_storage_per_agent_enabled = true;
    plan.max_storage_per_agent = 125;
    plan.max_storage_per_agent_ceiling = Some(200);
    plan.max_storage_per_agent_user_configurable = true;
    deps.plan_service()
        .create_initial_plans(&HashMap::from([("reseeded".to_string(), plan.clone())]))
        .await
        .unwrap();

    for (dimension, value) in [
        (AccountResourceOverrideDimension::MaxMemoryPerWorker, 150),
        (AccountResourceOverrideDimension::MaxDiskSpacePerWorker, 175),
    ] {
        deps.account_resource_override_repo
            .upsert(AccountResourceOverrideRecord {
                account_id,
                dimension,
                source: AccountResourceOverrideSource::SelfService,
                override_value: value.into(),
                reason: AccountResourceOverrideReason::UserSelfServe,
                expires_at: None,
                created_by: account_id,
                created_at: SqlDateTime::now(),
            })
            .await
            .unwrap();
    }

    plan.max_memory_per_agent_user_configurable = false;
    plan.max_storage_per_agent_user_configurable = false;

    deps.plan_service()
        .create_initial_plans(&HashMap::from([("reseeded".to_string(), plan.clone())]))
        .await
        .unwrap();

    let now = SqlDateTime::now();
    assert_eq!(
        deps.account_resource_override_repo
            .get_active_value(
                account_id,
                AccountResourceOverrideDimension::MaxMemoryPerWorker,
                &now,
            )
            .await
            .unwrap()
            .map(|value| value.get()),
        None
    );
    assert_eq!(
        deps.account_resource_override_repo
            .get_active_value(
                account_id,
                AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
                &now,
            )
            .await
            .unwrap()
            .map(|value| value.get()),
        None
    );

    let usage = deps
        .account_usage_repo
        .get(account_id, &now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(usage.max_memory_per_worker.override_value, None);
    assert_eq!(
        usage.max_memory_per_worker.effective_value,
        finite_limit(100)
    );
    assert_eq!(usage.storage_limit.override_value, None);
    assert_eq!(
        usage.storage_limit.effective_value,
        finite_storage_limit(125)
    );

    plan.max_memory_per_agent_user_configurable = true;
    plan.max_storage_per_agent_user_configurable = true;
    deps.plan_service()
        .create_initial_plans(&HashMap::from([("reseeded".to_string(), plan)]))
        .await
        .unwrap();

    let usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(usage.max_memory_per_worker.override_value, None);
    assert_eq!(
        usage.max_memory_per_worker.effective_value,
        finite_limit(100)
    );
    assert_eq!(usage.storage_limit.override_value, None);
    assert_eq!(
        usage.storage_limit.effective_value,
        finite_storage_limit(125)
    );
}

pub async fn test_plan_monthly_amounts_are_upserted(deps: &Deps) {
    let mut plan = deps
        .plan_repo
        .get_by_id(deps.test_plan_id())
        .await
        .unwrap()
        .unwrap();
    let plan_id = new_repo_uuid();
    plan.plan_id = plan_id;
    plan.name = format!("MONTHLY_AMOUNTS_{plan_id}");
    plan.monthly_compute_gcu = 2.into();
    plan.monthly_memory_gb_seconds = 3.into();
    plan.monthly_durable_storage_gb_month = 5.into();
    plan.monthly_ephemeral_storage_gb_month = 7.into();
    deps.plan_repo.create_or_update(plan).await.unwrap();

    let seeded = deps.plan_repo.get_by_id(plan_id).await.unwrap().unwrap();
    assert_eq!(seeded.monthly_compute_gcu.get(), 2);
    assert_eq!(seeded.monthly_memory_gb_seconds.get(), 3);
    assert_eq!(seeded.monthly_durable_storage_gb_month.get(), 5);
    assert_eq!(seeded.monthly_ephemeral_storage_gb_month.get(), 7);
    let account_id = deps.create_account().await.revision.account_id;
    deps.account_service()
        .set_plan(
            AccountId(account_id),
            AccountSetPlan {
                current_revision: AccountRevision::INITIAL,
                plan: PlanId(plan_id),
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();
    let mut usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    usage.metering = Some(ResourceUsageMetering::all_enabled());
    deps.account_usage_repo.add(&usage).await.unwrap();
    let policy = deps
        .account_usage_service()
        .get_resource_policy(AccountId(account_id), &AuthCtx::System)
        .await
        .unwrap();
    assert_eq!(policy.monthly.compute_gcu.plan_amount, Some(2));
    assert_eq!(policy.monthly.compute_gcu.resolved_monthly_amount, Some(2));
    assert_eq!(policy.monthly.memory_gb_seconds.plan_amount, Some(3));
    assert_eq!(
        policy.monthly.memory_gb_seconds.resolved_monthly_amount,
        Some(3)
    );
    assert_eq!(
        policy
            .monthly
            .durable_storage_gb_month
            .resolved_monthly_amount,
        Some(5)
    );
    assert_eq!(
        policy
            .monthly
            .ephemeral_storage_gb_month
            .resolved_monthly_amount,
        Some(7)
    );

    let mut updated = seeded;
    updated.monthly_compute_gcu = 11.into();
    updated.monthly_memory_gb_seconds = 13.into();
    updated.monthly_durable_storage_gb_month = 17.into();
    updated.monthly_ephemeral_storage_gb_month = 19.into();
    deps.plan_repo.create_or_update(updated).await.unwrap();

    let loaded = deps.plan_repo.get_by_id(plan_id).await.unwrap().unwrap();
    assert_eq!(loaded.monthly_compute_gcu.get(), 11);
    assert_eq!(loaded.monthly_memory_gb_seconds.get(), 13);
    assert_eq!(loaded.monthly_durable_storage_gb_month.get(), 17);
    assert_eq!(loaded.monthly_ephemeral_storage_gb_month.get(), 19);
    let policy = deps
        .account_usage_service()
        .get_resource_policy(AccountId(account_id), &AuthCtx::System)
        .await
        .unwrap();
    assert_eq!(policy.monthly.compute_gcu.plan_amount, Some(11));
    assert_eq!(policy.monthly.compute_gcu.resolved_monthly_amount, Some(11));
    assert_eq!(policy.monthly.memory_gb_seconds.plan_amount, Some(13));
    assert_eq!(
        policy.monthly.memory_gb_seconds.resolved_monthly_amount,
        Some(13)
    );
    assert_eq!(
        policy
            .monthly
            .durable_storage_gb_month
            .resolved_monthly_amount,
        Some(17)
    );
    assert_eq!(
        policy
            .monthly
            .ephemeral_storage_gb_month
            .resolved_monthly_amount,
        Some(19)
    );

    let listed = deps
        .plan_repo
        .list()
        .await
        .unwrap()
        .into_iter()
        .find(|plan| plan.plan_id == plan_id)
        .expect("updated plan must be listed");
    assert_eq!(listed.monthly_compute_gcu.get(), 11);
    assert_eq!(listed.monthly_memory_gb_seconds.get(), 13);
    assert_eq!(listed.monthly_durable_storage_gb_month.get(), 17);
    assert_eq!(listed.monthly_ephemeral_storage_gb_month.get(), 19);
}

pub async fn test_plan_reseed_clamps_overrides_before_range_expansion(deps: &Deps) {
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let current_plan = deps
        .plan_repo
        .get_by_id(account.revision.plan_id)
        .await
        .unwrap()
        .unwrap();
    let mut plan = RegistryServiceConfig::default()
        .initial_plans
        .remove("default")
        .unwrap();
    plan.plan_id = PlanId(account.revision.plan_id);
    plan.monthly_compute_gcu = current_plan.monthly_compute_gcu.get();
    plan.monthly_memory_gb_seconds = current_plan.monthly_memory_gb_seconds.get();
    plan.monthly_durable_storage_gb_month = current_plan.monthly_durable_storage_gb_month.get();
    plan.monthly_ephemeral_storage_gb_month = current_plan.monthly_ephemeral_storage_gb_month.get();
    plan.max_memory_per_agent = 25;
    plan.max_memory_per_agent_ceiling = 400;
    plan.max_memory_per_agent_user_configurable = true;
    plan.max_storage_per_agent_enabled = true;
    plan.max_storage_per_agent = 50;
    plan.max_storage_per_agent_ceiling = Some(400);
    plan.max_storage_per_agent_user_configurable = true;
    deps.plan_service()
        .create_initial_plans(&HashMap::from([("reseeded".to_string(), plan.clone())]))
        .await
        .unwrap();

    for (dimension, value) in [
        (AccountResourceOverrideDimension::MaxMemoryPerWorker, 50),
        (AccountResourceOverrideDimension::MaxDiskSpacePerWorker, 300),
    ] {
        deps.account_resource_override_repo
            .upsert(AccountResourceOverrideRecord {
                account_id,
                dimension,
                source: AccountResourceOverrideSource::SelfService,
                override_value: value.into(),
                reason: AccountResourceOverrideReason::UserSelfServe,
                expires_at: None,
                created_by: account_id,
                created_at: SqlDateTime::now(),
            })
            .await
            .unwrap();
    }

    plan.max_memory_per_agent = 100;
    plan.max_memory_per_agent_ceiling = 200;
    plan.max_storage_per_agent = 125;
    plan.max_storage_per_agent_ceiling = Some(250);

    deps.plan_service()
        .create_initial_plans(&HashMap::from([("reseeded".to_string(), plan.clone())]))
        .await
        .unwrap();

    let now = SqlDateTime::now();
    assert_eq!(
        deps.account_resource_override_repo
            .get_active_value(
                account_id,
                AccountResourceOverrideDimension::MaxMemoryPerWorker,
                &now,
            )
            .await
            .unwrap()
            .map(|value| value.get()),
        Some(100)
    );
    assert_eq!(
        deps.account_resource_override_repo
            .get_active_value(
                account_id,
                AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
                &now,
            )
            .await
            .unwrap()
            .map(|value| value.get()),
        Some(250)
    );

    plan.max_memory_per_agent = 25;
    plan.max_memory_per_agent_ceiling = 400;
    plan.max_storage_per_agent = 50;
    plan.max_storage_per_agent_ceiling = Some(400);
    deps.plan_service()
        .create_initial_plans(&HashMap::from([("reseeded".to_string(), plan)]))
        .await
        .unwrap();

    let usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        usage.max_memory_per_worker.override_value,
        Some(finite_limit(100))
    );
    assert_eq!(
        usage.max_memory_per_worker.effective_value,
        finite_limit(100)
    );
    assert_eq!(usage.storage_limit.override_value, Some(finite_limit(250)));
    assert_eq!(
        usage.storage_limit.effective_value,
        finite_storage_limit(250)
    );
}

pub async fn test_atomic_user_override_set_validates_current_policy(deps: &Deps) {
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let plan_id = account.revision.plan_id;
    let mut plan = deps.plan_repo.get_by_id(plan_id).await.unwrap().unwrap();
    plan.max_memory_per_worker = 100.into();
    plan.max_memory_per_worker_ceiling = 200.into();
    plan.max_memory_per_worker_user_configurable = true;
    deps.plan_repo.create_or_update(plan.clone()).await.unwrap();

    deps.account_resource_override_repo
        .set_user_override(
            account_id,
            AccountResourceOverrideDimension::MaxMemoryPerWorker,
            150,
            account_id,
        )
        .await
        .unwrap();

    plan.max_memory_per_worker = 160.into();
    plan.max_memory_per_worker_ceiling = 180.into();
    deps.plan_repo.create_or_update(plan.clone()).await.unwrap();
    assert!(matches!(
        deps.account_resource_override_repo
            .set_user_override(
                account_id,
                AccountResourceOverrideDimension::MaxMemoryPerWorker,
                150,
                account_id,
            )
            .await,
        Err(SetAccountResourceOverrideError::Policy(
            OverridePolicyViolation::BelowPlanDefault(160)
        ))
    ));
    assert_eq!(
        deps.account_resource_override_repo
            .get_active_value(
                account_id,
                AccountResourceOverrideDimension::MaxMemoryPerWorker,
                &SqlDateTime::now(),
            )
            .await
            .unwrap()
            .map(|value| value.get()),
        Some(160)
    );

    plan.max_memory_per_worker_user_configurable = false;
    deps.plan_repo.create_or_update(plan).await.unwrap();
    assert!(matches!(
        deps.account_resource_override_repo
            .set_user_override(
                account_id,
                AccountResourceOverrideDimension::MaxMemoryPerWorker,
                170,
                account_id,
            )
            .await,
        Err(SetAccountResourceOverrideError::Policy(
            OverridePolicyViolation::NotUserConfigurable
        ))
    ));
    assert_eq!(
        deps.account_resource_override_repo
            .get_active_value(
                account_id,
                AccountResourceOverrideDimension::MaxMemoryPerWorker,
                &SqlDateTime::now(),
            )
            .await
            .unwrap(),
        None
    );
}

async fn wait_for_postgres_locks(pool: &PostgresPool, query_fragment: &str, expected: i64) {
    let pattern = format!("%{query_fragment}%");
    for _ in 0..100 {
        let mut api = pool.with_ro("test", "wait_for_override_policy_lock");
        let (count,): (i64,) = api
            .fetch_one_as(
                sqlx::query_as(
                    "SELECT COUNT(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE $1",
                )
                .bind(&pattern),
            )
            .await
            .unwrap();
        if count >= expected {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {expected} PostgreSQL locks matching {query_fragment}");
}

async fn wait_for_postgres_lock(pool: &PostgresPool, query_fragment: &str) {
    wait_for_postgres_locks(pool, query_fragment, 1).await;
}

pub async fn test_atomic_user_override_set_racing_account_plan_change(deps: &Deps) {
    let TestDb::Postgres(pool) = &deps.test_db else {
        panic!("this race depends on PostgreSQL row-lock semantics");
    };
    let pool = pool.clone();
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let mut destination_plan = deps
        .plan_repo
        .get_by_id(account.revision.plan_id)
        .await
        .unwrap()
        .unwrap();
    let destination_plan_id = new_repo_uuid();
    destination_plan.plan_id = destination_plan_id;
    destination_plan.name = format!("NONCONFIGURABLE_PLAN_{destination_plan_id}");
    destination_plan.max_memory_per_worker = 100.into();
    destination_plan.max_memory_per_worker_ceiling = 200.into();
    destination_plan.max_memory_per_worker_user_configurable = false;
    deps.plan_repo
        .create_or_update(destination_plan)
        .await
        .unwrap();

    let mut blocker = pool
        .with_rw("test", "block_nonconfigurable_account_plan_change")
        .begin()
        .await
        .unwrap();
    blocker
        .execute(
            sqlx::query("SELECT plan_id FROM plans WHERE plan_id = $1 FOR UPDATE")
                .bind(destination_plan_id),
        )
        .await
        .unwrap();

    let plan_change_task = tokio::spawn({
        let account_service = deps.account_service();
        async move {
            account_service
                .set_plan(
                    AccountId(account_id),
                    AccountSetPlan {
                        current_revision: AccountRevision::INITIAL,
                        plan: PlanId(destination_plan_id),
                    },
                    &AuthCtx::System,
                )
                .await
        }
    });
    wait_for_postgres_lock(&pool, "FROM plans").await;

    let set_task = tokio::spawn({
        let override_repo = deps.account_resource_override_repo.clone();
        async move {
            override_repo
                .set_user_override(
                    account_id,
                    AccountResourceOverrideDimension::MaxMemoryPerWorker,
                    150,
                    account_id,
                )
                .await
        }
    });
    wait_for_postgres_lock(&pool, "SELECT account_id").await;
    blocker.commit().await.unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(5), plan_change_task)
        .await
        .expect("account Plan change remained blocked")
        .unwrap()
        .unwrap();
    let set_result = tokio::time::timeout(std::time::Duration::from_secs(5), set_task)
        .await
        .expect("override set remained blocked")
        .unwrap();
    assert!(matches!(
        set_result,
        Err(SetAccountResourceOverrideError::Policy(
            OverridePolicyViolation::NotUserConfigurable
        ))
    ));
    assert_eq!(
        deps.account_resource_override_repo
            .get_active_value(
                account_id,
                AccountResourceOverrideDimension::MaxMemoryPerWorker,
                &SqlDateTime::now(),
            )
            .await
            .unwrap(),
        None
    );

    let mut expanded = deps
        .plan_repo
        .get_by_id(destination_plan_id)
        .await
        .unwrap()
        .unwrap();
    expanded.max_memory_per_worker_user_configurable = true;
    deps.plan_repo.create_or_update(expanded).await.unwrap();
    assert_eq!(
        deps.account_resource_override_repo
            .get_active_value(
                account_id,
                AccountResourceOverrideDimension::MaxMemoryPerWorker,
                &SqlDateTime::now(),
            )
            .await
            .unwrap(),
        None
    );
}

pub async fn test_atomic_user_override_set_racing_range_shrink(deps: &Deps) {
    let TestDb::Postgres(pool) = &deps.test_db else {
        panic!("this race depends on PostgreSQL row-lock semantics");
    };
    let pool = pool.clone();
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let plan_id = account.revision.plan_id;
    let mut plan = deps.plan_repo.get_by_id(plan_id).await.unwrap().unwrap();
    plan.max_memory_per_worker = 100.into();
    plan.max_memory_per_worker_ceiling = 300.into();
    plan.max_memory_per_worker_user_configurable = true;
    deps.plan_repo.create_or_update(plan.clone()).await.unwrap();

    let mut blocker = pool
        .with_rw("test", "block_range_shrink_plan_update")
        .begin()
        .await
        .unwrap();
    blocker
        .execute(
            sqlx::query("SELECT plan_id FROM plans WHERE plan_id = $1 FOR UPDATE").bind(plan_id),
        )
        .await
        .unwrap();

    let set_task = tokio::spawn({
        let override_repo = deps.account_resource_override_repo.clone();
        async move {
            override_repo
                .set_user_override(
                    account_id,
                    AccountResourceOverrideDimension::MaxMemoryPerWorker,
                    250,
                    account_id,
                )
                .await
        }
    });
    wait_for_postgres_lock(&pool, "FROM plans").await;

    plan.max_memory_per_worker_ceiling = 150.into();
    let policy_task = tokio::spawn({
        let plan_repo = DbPlanRepo::new(pool.clone());
        async move { plan_repo.create_or_update(plan).await }
    });
    wait_for_postgres_lock(&pool, "SELECT accounts.account_id").await;
    blocker.commit().await.unwrap();

    let set_policy = tokio::time::timeout(std::time::Duration::from_secs(5), set_task)
        .await
        .expect("override set remained blocked")
        .unwrap()
        .unwrap();
    assert_eq!(set_policy.ceiling, 300);
    tokio::time::timeout(std::time::Duration::from_secs(5), policy_task)
        .await
        .expect("policy update remained blocked")
        .unwrap()
        .unwrap();
    assert_eq!(
        deps.account_resource_override_repo
            .get_active_value(
                account_id,
                AccountResourceOverrideDimension::MaxMemoryPerWorker,
                &SqlDateTime::now(),
            )
            .await
            .unwrap()
            .map(|value| value.get()),
        Some(150)
    );

    let mut expanded = deps.plan_repo.get_by_id(plan_id).await.unwrap().unwrap();
    expanded.max_memory_per_worker_ceiling = 300.into();
    deps.plan_repo.create_or_update(expanded).await.unwrap();
    assert_eq!(
        deps.account_resource_override_repo
            .get_active_value(
                account_id,
                AccountResourceOverrideDimension::MaxMemoryPerWorker,
                &SqlDateTime::now(),
            )
            .await
            .unwrap()
            .map(|value| value.get()),
        Some(150)
    );
}

async fn create_disk_override_plan(deps: &Deps, account_id: Uuid, user_configurable: bool) -> Uuid {
    let destination_plan_id = new_repo_uuid();
    deps.plan_repo
        .create_or_update(PlanRecord {
            plan_id: destination_plan_id,
            name: format!("DISK_OVERRIDE_PLAN_{destination_plan_id}"),
            total_app_count: 3.into(),
            total_env_count: 10.into(),
            total_component_count: 15.into(),
            total_worker_connection_count: 25.into(),
            total_component_storage_bytes: 1000.into(),
            total_blob_storage_bytes: 1_000_000_000_000_000_000u64.into(),
            monthly_component_upload_limit_bytes: 3000.into(),
            max_memory_per_worker: 1024.into(),
            max_memory_per_worker_ceiling: 2048.into(),
            max_memory_per_worker_user_configurable: user_configurable,
            monthly_compute_gcu: 1.into(),
            monthly_memory_gb_seconds: 1024.into(),
            monthly_durable_storage_gb_month: 2.into(),
            monthly_ephemeral_storage_gb_month: 3.into(),
            overage_eligible: false,
            max_table_elements_per_worker: 16384.into(),
            max_disk_space_per_worker_enabled: true,
            max_disk_space_per_worker: 1024.into(),
            max_disk_space_per_worker_ceiling: 2048.into(),
            max_disk_space_per_worker_user_configurable: user_configurable,
            per_invocation_http_call_limit: u64::MAX.into(),
            per_invocation_rpc_call_limit: u64::MAX.into(),
            monthly_http_call_limit: 5000.into(),
            monthly_rpc_call_limit: 5000.into(),
            max_concurrent_agents_per_executor: 1_000_000_000_000_000_000u64.into(),
            oplog_writes_per_second: 1_000_000_000_000_000_000u64.into(),
        })
        .await
        .unwrap();
    deps.account_resource_override_repo
        .upsert(AccountResourceOverrideRecord {
            account_id,
            dimension: AccountResourceOverrideDimension::MaxDiskSpacePerWorker,
            source: AccountResourceOverrideSource::SelfService,
            override_value: 512.into(),
            reason: AccountResourceOverrideReason::UserSelfServe,
            expires_at: None,
            created_by: account_id,
            created_at: SqlDateTime::now(),
        })
        .await
        .unwrap();
    deps.account_resource_override_repo
        .upsert(AccountResourceOverrideRecord {
            account_id,
            dimension: AccountResourceOverrideDimension::MaxMemoryPerWorker,
            source: AccountResourceOverrideSource::SelfService,
            override_value: 4096.into(),
            reason: AccountResourceOverrideReason::UserSelfServe,
            expires_at: None,
            created_by: account_id,
            created_at: SqlDateTime::now(),
        })
        .await
        .unwrap();

    destination_plan_id
}

pub async fn test_plan_change_clamps_disk_override(deps: &Deps) {
    let account = deps.create_account().await;
    let destination_plan_id =
        create_disk_override_plan(deps, account.revision.account_id, true).await;

    deps.account_service()
        .set_plan(
            AccountId(account.revision.account_id),
            AccountSetPlan {
                current_revision: AccountRevision::INITIAL,
                plan: PlanId(destination_plan_id),
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let storage_limit = deps
        .account_usage_repo
        .get(account.revision.account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap()
        .storage_limit;
    assert_eq!(storage_limit.override_value, Some(finite_limit(1024)));
    assert_eq!(storage_limit.effective_value, finite_storage_limit(1024));
    let usage = deps
        .account_usage_repo
        .get(account.revision.account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        usage.max_memory_per_worker.override_value,
        Some(finite_limit(2048))
    );
    assert_eq!(
        usage.max_memory_per_worker.effective_value,
        finite_limit(2048)
    );
}

pub async fn test_plan_change_clears_forbidden_disk_override(deps: &Deps) {
    let account = deps.create_account().await;
    let destination_plan_id =
        create_disk_override_plan(deps, account.revision.account_id, false).await;

    deps.account_service()
        .set_plan(
            AccountId(account.revision.account_id),
            AccountSetPlan {
                current_revision: AccountRevision::INITIAL,
                plan: PlanId(destination_plan_id),
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let storage_limit = deps
        .account_usage_repo
        .get(account.revision.account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap()
        .storage_limit;
    assert_eq!(storage_limit.override_value, None);
    assert_eq!(storage_limit.effective_value, finite_storage_limit(1024));
    let usage = deps
        .account_usage_repo
        .get(account.revision.account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(usage.max_memory_per_worker.override_value, None);
    assert_eq!(
        usage.max_memory_per_worker.effective_value,
        finite_limit(1024)
    );
}

pub async fn test_account_usage(deps: &Deps) {
    let user = deps.create_account().await;
    let now = SqlDateTime::now();

    let mut usage = deps
        .account_usage_repo
        .get(user.revision.account_id, &now)
        .await
        .unwrap()
        .unwrap();

    for usage_type in UsageType::iter() {
        let limit: u64 = match usage_type {
            UsageType::TotalAppCount => 3,
            UsageType::TotalEnvCount => 10,
            UsageType::TotalComponentCount => 15,
            UsageType::TotalWorkerConnectionCount => 25,
            UsageType::TotalComponentStorageBytes => 1000,
            UsageType::TotalBlobStorageBytes => 1_000_000_000_000_000_000,
            UsageType::MonthlyComponentUploadLimitBytes => 3000,
            UsageType::MonthlyHttpCalls => 5000,
            UsageType::MonthlyRpcCalls => 5000,
            UsageType::MonthlyGasLimit
            | UsageType::MonthlyDurableAgentStorageByteSeconds
            | UsageType::MonthlyEphemeralStorageByteSeconds => u64::MAX,
            UsageType::MonthlyMemoryGbSeconds => 6000,
        };
        let plan_limit = usage.plan.limit(usage_type);
        assert!(plan_limit == limit);

        check!(usage.usage(usage_type) == 0, "{usage_type:?}");
        assert!(usage.add_change(usage_type, 1));
        check!(usage.change(usage_type) == 1, "{usage_type:?}");
    }

    let increased_usage = usage;

    {
        deps.account_usage_repo.add(&increased_usage).await.unwrap();
        let usage = deps
            .account_usage_repo
            .get(user.revision.account_id, &now)
            .await
            .unwrap()
            .unwrap();
        for usage_type in UsageType::iter() {
            if usage_type.tracking() == UsageTracking::Stats {
                check!(usage.usage(usage_type) == 1, "{usage_type:?}");
            } else {
                check!(usage.usage(usage_type) == 0, "{usage_type:?}");
            }
            check!(usage.change(usage_type) == 0, "{usage_type:?}");
        }
    }

    {
        deps.account_usage_repo.add(&increased_usage).await.unwrap();
        deps.account_usage_repo.add(&increased_usage).await.unwrap();
        let usage = deps
            .account_usage_repo
            .get(user.revision.account_id, &now)
            .await
            .unwrap()
            .unwrap();

        for usage_type in UsageType::iter() {
            if usage_type.tracking() == UsageTracking::Stats {
                check!(usage.usage(usage_type) == 3, "{usage_type:?}");
            } else {
                check!(usage.usage(usage_type) == 0, "{usage_type:?}");
            }
            check!(usage.change(usage_type) == 0, "{usage_type:?}");
        }
    }

    {
        let mut usage = deps
            .account_usage_repo
            .get(user.revision.account_id, &now)
            .await
            .unwrap()
            .unwrap();

        for usage_type in UsageType::iter() {
            let within_limit = matches!(
                usage_type,
                UsageType::MonthlyGasLimit
                    | UsageType::MonthlyDurableAgentStorageByteSeconds
                    | UsageType::MonthlyEphemeralStorageByteSeconds
                    | UsageType::TotalBlobStorageBytes
            );
            check!(usage.add_change(usage_type, 1000000) == within_limit);
        }
        // Fuel statistics retain overshoot; the resolved GCU allowance still limits admission.
        let metering = golem_service_base::clients::registry::ResourceUsageMetering::all_enabled();
        let remaining = usage
            .resource_limits(metering)
            .unwrap()
            .monthly_policy
            .available_fuel;
        assert_eq!(usage.plan.monthly_compute_gcu.get(), 2);
        assert_eq!(remaining, 2 * FUEL_PER_GCU - 1_000_003);
        assert!(usage.add_change(
            UsageType::MonthlyGasLimit,
            i64::try_from(remaining + 1).unwrap()
        ));
        assert_eq!(
            usage.final_value(UsageType::MonthlyGasLimit),
            2 * FUEL_PER_GCU + 1
        );
        assert_eq!(
            usage
                .resource_limits(metering)
                .unwrap()
                .monthly_policy
                .available_fuel,
            0
        );
    }

    {
        let mut usage = deps
            .account_usage_repo
            .get(user.revision.account_id, &now)
            .await
            .unwrap()
            .unwrap();
        for usage_type in UsageType::iter() {
            usage.add_change(usage_type, -2);
        }
        deps.account_usage_repo.add(&usage).await.unwrap();

        let usage = deps
            .account_usage_repo
            .get(user.revision.account_id, &now)
            .await
            .unwrap()
            .unwrap();
        for usage_type in UsageType::iter() {
            if usage_type.tracking() == UsageTracking::Stats {
                check!(usage.usage(usage_type) == 1, "{usage_type:?}");
            }
        }

        let resource_limits_usage = deps
            .account_usage_repo
            .get_for_resource_limits(
                user.revision.account_id,
                &now,
                golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
            )
            .await
            .unwrap()
            .unwrap();
        for usage_type in UsageType::iter() {
            if usage_type.tracking() == UsageTracking::Stats {
                check!(
                    resource_limits_usage.usage(usage_type) == usage.usage(usage_type),
                    "{usage_type:?}"
                );
            }
        }
    }

    {
        let app = deps
            .application_repo
            .create(
                user.revision.account_id,
                ApplicationRevisionRecord {
                    application_id: new_repo_uuid(),
                    revision_id: 0,
                    name: "test-app".to_string(),
                    audit: DeletableRevisionAuditFields::new(user.revision.account_id),
                },
            )
            .await
            .unwrap();

        let env_revision = EnvironmentRevisionRecord {
            environment_id: new_repo_uuid(),
            revision_id: 0,
            name: "env".to_string(),
            hash: SqlBlake3Hash::empty(),
            audit: DeletableRevisionAuditFields::new(user.revision.account_id),
            compatibility_check: false,
            tool_compatibility_mode: "structural-subtype".to_string(),
            version_check: false,
            security_overrides: false,
        };
        let env = deps
            .environment_repo
            .create(
                app.revision.application_id,
                env_revision.clone(),
                test_environment_default_card_record(env_revision.environment_id),
            )
            .await
            .unwrap();
        let _component = deps
            .component_repo
            .create(
                env.revision.environment_id,
                "component",
                ComponentRevisionRecord {
                    component_id: Default::default(),
                    revision_id: 0,
                    hash: SqlBlake3Hash::empty(),
                    audit: DeletableRevisionAuditFields::new(user.revision.account_id),
                    size: 0.into(),
                    metadata: Blob::new(ComponentMetadata::from_parts(
                        KnownExports::default(),
                        vec![],
                        vec![],
                        BTreeMap::new(),
                    )),
                    object_store_key: "".to_string(),
                    binary_hash: SqlBlake3Hash::empty(),
                    package_metadata: None,
                },
                Vec::new(),
            )
            .await
            .unwrap();

        let usage = deps
            .account_usage_repo
            .get(user.revision.account_id, &now)
            .await
            .unwrap()
            .unwrap();
        check!(usage.usage(UsageType::TotalAppCount) == 1);
        check!(usage.usage(UsageType::TotalEnvCount) == 1);
        check!(usage.usage(UsageType::TotalComponentCount) == 1);
    }

    deps.account_usage_repo
        .set_total_usage(
            user.revision.account_id,
            UsageType::TotalBlobStorageBytes,
            41,
        )
        .await
        .unwrap();
    deps.account_usage_repo
        .set_total_usage(
            user.revision.account_id,
            UsageType::TotalBlobStorageBytes,
            7,
        )
        .await
        .unwrap();
    let usage = deps
        .account_usage_repo
        .get(user.revision.account_id, &now)
        .await
        .unwrap()
        .unwrap();
    check!(usage.usage(UsageType::TotalBlobStorageBytes) == 7);

    let application = deps.create_application(user.revision.account_id).await;
    let environment = deps.create_env(application.revision.application_id).await;
    let custom_namespace = golem_service_base::storage::blob::BlobStorageNamespace::CustomStorage {
        environment_id: EnvironmentId(environment.revision.environment_id),
    };
    deps.blob_storage
        .create_dir(
            "test",
            "blob_usage_reconciliation",
            custom_namespace.clone(),
            std::path::Path::new("container"),
        )
        .await
        .unwrap();
    deps.blob_storage
        .put_raw(
            "test",
            "blob_usage_reconciliation",
            custom_namespace,
            std::path::Path::new("container/object"),
            &[1, 2, 3, 4, 5],
        )
        .await
        .unwrap();
    deps.blob_storage
        .put_raw(
            "test",
            "blob_usage_reconciliation",
            golem_service_base::storage::blob::BlobStorageNamespace::InitialAgentFiles {
                environment_id: EnvironmentId(environment.revision.environment_id),
            },
            std::path::Path::new("not-chargeable"),
            &[0; 100],
        )
        .await
        .unwrap();
    let _ = deps
        .environment_repo
        .delete(EnvironmentRevisionRecord {
            revision_id: environment.revision.revision_id + 1,
            ..environment.revision.clone()
        })
        .await
        .unwrap();

    let reconciliation_interval = std::time::Duration::from_secs(1);
    let account_usage_service =
        deps.account_usage_service_with_reconciliation_interval(reconciliation_interval);
    account_usage_service
        .get_resouce_limits(
            AccountId(user.revision.account_id),
            golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
            &golem_service_base::model::auth::AuthCtx::System,
        )
        .await
        .unwrap();
    for _ in 0..100 {
        let usage = deps
            .account_usage_repo
            .get(user.revision.account_id, &now)
            .await
            .unwrap()
            .unwrap();
        if usage.usage(UsageType::TotalBlobStorageBytes) == 5 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let reconciled = deps
        .account_usage_repo
        .get(user.revision.account_id, &now)
        .await
        .unwrap()
        .unwrap();
    check!(reconciled.usage(UsageType::TotalBlobStorageBytes) == 5);

    let mut delayed_updates = std::collections::HashMap::new();
    delayed_updates.insert(
        AccountId(user.revision.account_id),
        golem_registry_service::services::account_usage::ResourceUsageUpdate {
            fuel_delta: 0,
            http_call_count_delta: 0,
            rpc_call_count_delta: 0,
            durable_storage_byte_seconds_delta: 0,
            ephemeral_storage_byte_seconds_delta: 0,
            memory_gb_seconds_delta: 0,
            blob_storage_bytes_delta: 5,
            period: golem_common::model::account_usage::AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 0,
            monthly_policy_revision: 0,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
            metering: ResourceUsageMetering::all_enabled(),
        },
    );
    account_usage_service
        .update_resource_usage(delayed_updates, &AuthCtx::System)
        .await
        .unwrap();
    let temporarily_overcounted = deps
        .account_usage_repo
        .get(user.revision.account_id, &now)
        .await
        .unwrap()
        .unwrap();
    check!(temporarily_overcounted.usage(UsageType::TotalBlobStorageBytes) == 10);

    tokio::time::sleep(reconciliation_interval).await;
    account_usage_service
        .get_resouce_limits(
            AccountId(user.revision.account_id),
            golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
            &AuthCtx::System,
        )
        .await
        .unwrap();
    for _ in 0..100 {
        let usage = deps
            .account_usage_repo
            .get(user.revision.account_id, &now)
            .await
            .unwrap()
            .unwrap();
        if usage.usage(UsageType::TotalBlobStorageBytes) == 5 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let converged = deps
        .account_usage_repo
        .get(user.revision.account_id, &now)
        .await
        .unwrap()
        .unwrap();
    check!(converged.usage(UsageType::TotalBlobStorageBytes) == 5);

    deps.account_usage_repo
        .set_total_usage(
            user.revision.account_id,
            UsageType::TotalBlobStorageBytes,
            99,
        )
        .await
        .unwrap();
    let fail_once_storage = Arc::new(FailOnceListBlobStorage::new(deps.blob_storage.clone()));
    let retrying_service = AccountUsageService::new(
        deps.account_usage_repo.clone(),
        deps.account_service(),
        deps.environment_repo.clone(),
        fail_once_storage.clone(),
        true,
        std::time::Duration::from_secs(60),
    );
    retrying_service
        .get_resouce_limits(
            AccountId(user.revision.account_id),
            golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
            &AuthCtx::System,
        )
        .await
        .unwrap();
    for _ in 0..100 {
        if fail_once_storage.list_attempts.load(Ordering::Acquire) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let retained_after_failed_sweep = deps
        .account_usage_repo
        .get(user.revision.account_id, &now)
        .await
        .unwrap()
        .unwrap();
    check!(retained_after_failed_sweep.usage(UsageType::TotalBlobStorageBytes) == 99);

    for _ in 0..100 {
        retrying_service
            .get_resouce_limits(
                AccountId(user.revision.account_id),
                golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
                &AuthCtx::System,
            )
            .await
            .unwrap();
        let usage = deps
            .account_usage_repo
            .get(user.revision.account_id, &now)
            .await
            .unwrap()
            .unwrap();
        if usage.usage(UsageType::TotalBlobStorageBytes) == 5 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let converged_after_retry = deps
        .account_usage_repo
        .get(user.revision.account_id, &now)
        .await
        .unwrap()
        .unwrap();
    check!(converged_after_retry.usage(UsageType::TotalBlobStorageBytes) == 5);
}

pub async fn test_account_usage_history(deps: &Deps) {
    use golem_service_base::model::auth::AuthCtx;

    let account = deps.create_account().await;
    let previous_month =
        SqlDateTime::new(Timestamp::now() - jiff::SignedDuration::from_hours((40) * 24));
    let older_month =
        SqlDateTime::new(Timestamp::now() - jiff::SignedDuration::from_hours((80) * 24));
    let mut usage = deps
        .account_usage_repo
        .get(account.revision.account_id, &previous_month)
        .await
        .unwrap()
        .unwrap();
    usage.add_change(UsageType::MonthlyDurableAgentStorageByteSeconds, 123);
    usage.add_change(UsageType::MonthlyEphemeralStorageByteSeconds, 456);
    usage.add_change(UsageType::MonthlyGasLimit, 789);
    usage.add_change(UsageType::MonthlyMemoryGbSeconds, 321);
    usage.metering = Some(
        golem_service_base::clients::registry::ResourceUsageMetering {
            compute: true,
            memory: false,
            filesystem: true,
        },
    );
    deps.account_usage_repo.add(&usage).await.unwrap();

    let mut older_usage = deps
        .account_usage_repo
        .get(account.revision.account_id, &older_month)
        .await
        .unwrap()
        .unwrap();
    older_usage.add_change(UsageType::MonthlyDurableAgentStorageByteSeconds, 999);
    deps.account_usage_repo.add(&older_usage).await.unwrap();

    let history = deps
        .account_usage_repo
        .get_usage_history(
            account.revision.account_id,
            golem_common::model::account_usage::AccountUsagePeriod {
                year: i32::from(jiff::tz::Offset::UTC.to_datetime(Timestamp::now()).year()),
                month: (jiff::tz::Offset::UTC.to_datetime(Timestamp::now()).month() as u32),
            },
            1,
        )
        .await
        .unwrap();

    assert_eq!(history.len(), 1);
    assert_eq!(history[0].durable_storage_byte_seconds, 123);
    assert_eq!(history[0].ephemeral_storage_byte_seconds, 456);
    assert_eq!(history[0].compute_fuel, 789);
    assert_eq!(history[0].memory_gb_seconds, 321);
    assert_eq!(
        history[0].metering,
        Some(ResourceUsageMetering {
            compute: true,
            memory: false,
            filesystem: true,
        })
    );

    let service_history = deps
        .account_usage_service()
        .get_usage_history(AccountId(account.revision.account_id), 1, &AuthCtx::System)
        .await
        .unwrap();
    assert_eq!(service_history.len(), 1);
    assert_eq!(service_history[0].usage.memory_gb_seconds, 321);
    assert_eq!(
        service_history[0].usage.metering.memory,
        golem_common::model::account_usage::MeteringStatus::Disabled
    );
}

pub async fn test_monthly_usage_mode_transitions(deps: &Deps) {
    let mut plan = deps
        .plan_repo
        .get_by_id(deps.test_plan_id())
        .await
        .unwrap()
        .unwrap();
    plan.overage_eligible = true;
    deps.plan_repo.create_or_update(plan.clone()).await.unwrap();

    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let initial = deps
        .account_usage_repo
        .get_monthly_usage_mode(account_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(initial.mode, MonthlyUsageMode::HardLimit);
    assert!(initial.overage_eligible);
    assert!(initial.latest_owner_transition.is_none());

    let mut usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    usage.add_change(UsageType::MonthlyGasLimit, 11);
    usage.add_change(UsageType::MonthlyMemoryGbSeconds, 13);
    usage.add_change(UsageType::MonthlyDurableAgentStorageByteSeconds, 17);
    usage.add_change(UsageType::MonthlyEphemeralStorageByteSeconds, 19);
    deps.account_usage_repo.add(&usage).await.unwrap();

    let enabled = deps
        .account_usage_repo
        .set_monthly_usage_mode(
            account_id,
            MonthlyUsageMode::AllowOverage,
            account_id,
            MonthlyUsageModeTransitionSource::Owner,
        )
        .await
        .unwrap();
    assert_eq!(enabled.previous_mode, MonthlyUsageMode::HardLimit);
    assert_eq!(enabled.new_mode, MonthlyUsageMode::AllowOverage);
    assert_eq!(enabled.revision, 1);
    assert_eq!(enabled.source, MonthlyUsageModeTransitionSource::Owner);
    assert_eq!(enabled.usage_baseline.compute_fuel, 11);
    assert_eq!(enabled.usage_baseline.memory_gb_seconds, 13);
    assert_eq!(enabled.usage_baseline.durable_storage_byte_seconds, 17);
    assert_eq!(enabled.usage_baseline.ephemeral_storage_byte_seconds, 19);
    let usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(usage.monthly_usage_mode, MonthlyUsageMode::AllowOverage);
    assert_eq!(
        usage
            .resource_limits(
                golem_service_base::clients::registry::ResourceUsageMetering::all_enabled()
            )
            .unwrap()
            .monthly_policy
            .mode,
        MonthlyUsageMode::AllowOverage
    );

    assert!(matches!(
        deps.account_usage_repo
            .set_monthly_usage_mode(
                account_id,
                MonthlyUsageMode::AllowOverage,
                account_id,
                MonthlyUsageModeTransitionSource::Owner,
            )
            .await,
        Err(SetMonthlyUsageModeError::ModeUnchanged(
            MonthlyUsageMode::AllowOverage
        ))
    ));
    assert_eq!(
        deps.account_usage_repo
            .get_monthly_usage_mode_transitions(account_id)
            .await
            .unwrap()
            .len(),
        1
    );

    let mut additional_usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    additional_usage.add_change(UsageType::MonthlyGasLimit, 2);
    additional_usage.add_change(UsageType::MonthlyMemoryGbSeconds, 3);
    additional_usage.add_change(UsageType::MonthlyDurableAgentStorageByteSeconds, 5);
    additional_usage.add_change(UsageType::MonthlyEphemeralStorageByteSeconds, 7);
    deps.account_usage_repo
        .add(&additional_usage)
        .await
        .unwrap();

    let disabled = deps
        .account_usage_repo
        .set_monthly_usage_mode(
            account_id,
            MonthlyUsageMode::HardLimit,
            account_id,
            MonthlyUsageModeTransitionSource::Owner,
        )
        .await
        .unwrap();
    assert_eq!(disabled.usage_baseline.compute_fuel, 13);
    assert_eq!(disabled.revision, 2);
    assert_eq!(disabled.usage_baseline.memory_gb_seconds, 16);
    assert_eq!(disabled.usage_baseline.durable_storage_byte_seconds, 22);
    assert_eq!(disabled.usage_baseline.ephemeral_storage_byte_seconds, 26);

    deps.account_usage_repo
        .set_monthly_usage_mode(
            account_id,
            MonthlyUsageMode::AllowOverage,
            account_id,
            MonthlyUsageModeTransitionSource::Owner,
        )
        .await
        .unwrap();
    let administrator_disabled = deps
        .account_usage_repo
        .set_monthly_usage_mode(
            account_id,
            MonthlyUsageMode::HardLimit,
            AccountId::SYSTEM.0,
            MonthlyUsageModeTransitionSource::Administrator,
        )
        .await
        .unwrap();
    assert_eq!(
        administrator_disabled.source,
        MonthlyUsageModeTransitionSource::Administrator
    );
    deps.account_usage_repo
        .set_monthly_usage_mode(
            account_id,
            MonthlyUsageMode::AllowOverage,
            account_id,
            MonthlyUsageModeTransitionSource::Owner,
        )
        .await
        .unwrap();
    plan.overage_eligible = false;
    deps.plan_repo.create_or_update(plan).await.unwrap();

    let state = deps
        .account_usage_repo
        .get_monthly_usage_mode(account_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.mode, MonthlyUsageMode::HardLimit);
    assert!(!state.overage_eligible);
    let usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(usage.monthly_usage_mode, MonthlyUsageMode::HardLimit);
    assert_eq!(
        usage
            .resource_limits(
                golem_service_base::clients::registry::ResourceUsageMetering::all_enabled()
            )
            .unwrap()
            .monthly_policy
            .mode,
        MonthlyUsageMode::HardLimit
    );
    assert!(matches!(
        deps.account_usage_repo
            .set_monthly_usage_mode(
                account_id,
                MonthlyUsageMode::AllowOverage,
                account_id,
                MonthlyUsageModeTransitionSource::Owner,
            )
            .await,
        Err(SetMonthlyUsageModeError::OverageNotEligible)
    ));
    assert_eq!(
        state.latest_owner_transition.unwrap().new_mode,
        MonthlyUsageMode::AllowOverage
    );
    let transitions = deps
        .account_usage_repo
        .get_monthly_usage_mode_transitions(account_id)
        .await
        .unwrap();
    assert_eq!(transitions.len(), 6);
    assert_eq!(
        transitions
            .iter()
            .map(|transition| transition.revision)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5, 6]
    );
    assert_eq!(
        transitions[3].source,
        MonthlyUsageModeTransitionSource::Administrator
    );
    assert_eq!(
        transitions.last().unwrap().source,
        MonthlyUsageModeTransitionSource::PlanEligibilityRemoved
    );
    assert_eq!(
        transitions.last().unwrap().new_mode,
        MonthlyUsageMode::HardLimit
    );

    let mut eligible_plan = deps
        .plan_repo
        .get_by_id(deps.test_plan_id())
        .await
        .unwrap()
        .unwrap();
    eligible_plan.overage_eligible = true;
    deps.plan_repo
        .create_or_update(eligible_plan.clone())
        .await
        .unwrap();
    let assigned_account = deps.create_account().await;
    deps.account_usage_repo
        .set_monthly_usage_mode(
            assigned_account.revision.account_id,
            MonthlyUsageMode::AllowOverage,
            assigned_account.revision.account_id,
            MonthlyUsageModeTransitionSource::Owner,
        )
        .await
        .unwrap();
    let ineligible_plan_id = new_repo_uuid();
    eligible_plan.plan_id = ineligible_plan_id;
    eligible_plan.name = format!("INELIGIBLE_PLAN_{ineligible_plan_id}");
    eligible_plan.overage_eligible = false;
    deps.plan_repo
        .create_or_update(eligible_plan)
        .await
        .unwrap();
    deps.account_service()
        .set_plan(
            AccountId(assigned_account.revision.account_id),
            AccountSetPlan {
                current_revision: AccountRevision::INITIAL,
                plan: PlanId(ineligible_plan_id),
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();
    let assigned_state = deps
        .account_usage_repo
        .get_monthly_usage_mode(assigned_account.revision.account_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(assigned_state.mode, MonthlyUsageMode::HardLimit);
    assert!(!assigned_state.overage_eligible);
    let assigned_transitions = deps
        .account_usage_repo
        .get_monthly_usage_mode_transitions(assigned_account.revision.account_id)
        .await
        .unwrap();
    assert_eq!(assigned_transitions.len(), 2);
    assert_eq!(
        assigned_transitions.last().unwrap().source,
        MonthlyUsageModeTransitionSource::IneligiblePlanAssigned
    );
}

pub async fn test_plan_eligibility_downgrade_serializes_with_account_assignment(deps: &Deps) {
    let TestDb::Postgres(pool) = &deps.test_db else {
        panic!("this race depends on PostgreSQL row-lock semantics");
    };
    let pool = pool.clone();

    let mut source_plan = deps
        .plan_repo
        .get_by_id(deps.test_plan_id())
        .await
        .unwrap()
        .unwrap();
    source_plan.overage_eligible = true;
    deps.plan_repo
        .create_or_update(source_plan.clone())
        .await
        .unwrap();

    let destination_plan_id = new_repo_uuid();
    let mut destination_plan = source_plan;
    destination_plan.plan_id = destination_plan_id;
    destination_plan.name = format!("OVERAGE_PLAN_{destination_plan_id}");
    destination_plan.monthly_compute_gcu = 2.into();
    deps.plan_repo
        .create_or_update(destination_plan.clone())
        .await
        .unwrap();

    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    deps.account_usage_repo
        .set_monthly_usage_mode(
            account_id,
            MonthlyUsageMode::AllowOverage,
            account_id,
            MonthlyUsageModeTransitionSource::Owner,
        )
        .await
        .unwrap();

    let mut blocker = pool
        .with_rw("test", "block_plan_eligibility_downgrade")
        .begin()
        .await
        .unwrap();
    blocker
        .execute(
            sqlx::query("SELECT plan_id FROM plans WHERE plan_id = $1 FOR UPDATE")
                .bind(destination_plan_id),
        )
        .await
        .unwrap();

    let assignment_task = tokio::spawn({
        let account_service = deps.account_service();
        async move {
            account_service
                .set_plan(
                    AccountId(account_id),
                    AccountSetPlan {
                        current_revision: AccountRevision::INITIAL,
                        plan: PlanId(destination_plan_id),
                    },
                    &AuthCtx::System,
                )
                .await
        }
    });
    wait_for_postgres_lock(&pool, "FROM plans").await;

    destination_plan.overage_eligible = false;
    let downgrade_task = tokio::spawn({
        let plan_repo = DbPlanRepo::new(pool.clone());
        async move { plan_repo.create_or_update(destination_plan).await }
    });
    wait_for_postgres_locks(&pool, "plans", 2).await;

    let grant_task = tokio::spawn({
        let repo = deps.account_resource_override_repo.clone();
        async move {
            repo.set_admin_grant(
                account_id,
                AccountResourceOverrideDimension::MonthlyComputeGcu,
                3,
                AdminResourceGrantReason::Support,
                None,
                account_id,
            )
            .await
        }
    });
    wait_for_postgres_lock(&pool, "FROM accounts").await;
    blocker.commit().await.unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(5), assignment_task)
        .await
        .expect("account Plan assignment remained blocked")
        .unwrap()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), downgrade_task)
        .await
        .expect("Plan eligibility downgrade remained blocked")
        .unwrap()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), grant_task)
        .await
        .expect("admin grant remained blocked")
        .unwrap()
        .unwrap();

    let state = deps
        .account_usage_repo
        .get_monthly_usage_mode(account_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.mode, MonthlyUsageMode::HardLimit);
    assert!(!state.overage_eligible);
    let transitions = deps
        .account_usage_repo
        .get_monthly_usage_mode_transitions(account_id)
        .await
        .unwrap();
    assert_eq!(transitions.len(), 2);
    assert_eq!(
        transitions.last().unwrap().source,
        MonthlyUsageModeTransitionSource::PlanEligibilityRemoved
    );

    let mut destination_plan = deps
        .plan_repo
        .get_by_id(destination_plan_id)
        .await
        .unwrap()
        .unwrap();
    destination_plan.overage_eligible = true;
    deps.plan_repo
        .create_or_update(destination_plan)
        .await
        .unwrap();
    assert_eq!(
        deps.account_usage_repo
            .get_monthly_usage_mode(account_id)
            .await
            .unwrap()
            .unwrap()
            .mode,
        MonthlyUsageMode::HardLimit
    );
}

async fn record_compute_usage_at_revision(deps: &Deps, account_id: Uuid, revision: u64, fuel: i64) {
    let mut usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    usage.monthly_usage_attribution = Some(MonthlyUsageAttribution {
        policy_revision: revision,
        memory_byte_nanoseconds_remainder: 0,
        durable_storage_byte_nanoseconds_remainder: 0,
        ephemeral_storage_byte_nanoseconds_remainder: 0,
    });
    usage.metering =
        Some(golem_service_base::clients::registry::ResourceUsageMetering::all_enabled());
    usage.add_change(UsageType::MonthlyGasLimit, fuel);
    deps.account_usage_repo.add(&usage).await.unwrap();
}

async fn register_current_monthly_policy(deps: &Deps, account_id: Uuid) -> u64 {
    deps.account_usage_repo
        .get_or_create_monthly_policy_revision(
            account_id,
            AccountUsagePeriod::current(),
            &SqlDateTime::now(),
            golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        )
        .await
        .unwrap()
        .revision()
}

pub async fn test_resource_reads_exclude_disabled_monthly_usage_and_baselines(deps: &Deps) {
    use golem_service_base::clients::registry::ResourceUsageMetering;

    for compute in [false, true] {
        for memory in [false, true] {
            for filesystem in [false, true] {
                let account_id = deps.create_account().await.revision.account_id;
                let revision = register_current_monthly_policy(deps, account_id).await;
                let date = SqlDateTime::now();
                let mut usage = deps
                    .account_usage_repo
                    .get(account_id, &date)
                    .await
                    .unwrap()
                    .unwrap();
                for (dimension, amount) in [
                    (UsageType::MonthlyGasLimit, 11),
                    (UsageType::MonthlyMemoryGbSeconds, 12),
                    (UsageType::MonthlyDurableAgentStorageByteSeconds, 13),
                    (UsageType::MonthlyEphemeralStorageByteSeconds, 14),
                    (UsageType::MonthlyHttpCalls, 15),
                ] {
                    assert!(usage.add_change(dimension, amount));
                }
                usage.metering = Some(ResourceUsageMetering::all_enabled());
                usage.monthly_usage_attribution = Some(MonthlyUsageAttribution {
                    policy_revision: revision,
                    memory_byte_nanoseconds_remainder: 16,
                    durable_storage_byte_nanoseconds_remainder: 17,
                    ephemeral_storage_byte_nanoseconds_remainder: 18,
                });
                deps.account_usage_repo.add(&usage).await.unwrap();

                let metering = ResourceUsageMetering {
                    compute,
                    memory,
                    filesystem,
                };
                let resolved = deps
                    .account_usage_repo
                    .get_for_resource_limits(account_id, &date, metering)
                    .await
                    .unwrap()
                    .unwrap();
                let expected = (
                    if compute { 11 } else { 0 },
                    if memory { 12 } else { 0 },
                    if memory { 16 } else { 0 },
                    if filesystem { 13 } else { 0 },
                    if filesystem { 17 } else { 0 },
                    if filesystem { 14 } else { 0 },
                    if filesystem { 18 } else { 0 },
                );
                assert_eq!(
                    (
                        resolved.usage(UsageType::MonthlyGasLimit) as i64,
                        resolved.usage(UsageType::MonthlyMemoryGbSeconds) as i64,
                        resolved.monthly_memory_byte_nanoseconds_remainder as i64,
                        resolved.usage(UsageType::MonthlyDurableAgentStorageByteSeconds) as i64,
                        resolved.monthly_durable_storage_byte_nanoseconds_remainder as i64,
                        resolved.usage(UsageType::MonthlyEphemeralStorageByteSeconds) as i64,
                        resolved.monthly_ephemeral_storage_byte_nanoseconds_remainder as i64,
                    ),
                    expected,
                    "{metering:?}"
                );
                assert_eq!(resolved.usage(UsageType::MonthlyHttpCalls), 15);
                assert_eq!(
                    resolved.max_memory_per_worker_value,
                    usage.max_memory_per_worker_value
                );

                if metering.any_enabled() && metering != ResourceUsageMetering::all_enabled() {
                    assert!(resolved.monthly_policy_revision > revision);
                    let query = "SELECT CAST(baseline_compute_fuel AS BIGINT), CAST(baseline_memory_gb_seconds AS BIGINT), CAST(baseline_memory_byte_nanoseconds_remainder AS BIGINT), CAST(baseline_durable_storage_byte_seconds AS BIGINT), CAST(baseline_durable_storage_byte_nanoseconds_remainder AS BIGINT), CAST(baseline_ephemeral_storage_byte_seconds AS BIGINT), CAST(baseline_ephemeral_storage_byte_nanoseconds_remainder AS BIGINT) FROM account_monthly_policy_revisions WHERE account_id = $1 AND revision = $2";
                    let baseline: (i64, i64, i64, i64, i64, i64, i64) = match &deps.test_db {
                        TestDb::Postgres(pool) => pool
                            .with_ro("test", "partial_meter_baseline")
                            .fetch_one_as(
                                sqlx::query_as(query)
                                    .bind(account_id)
                                    .bind(resolved.monthly_policy_revision as i64),
                            )
                            .await
                            .unwrap(),
                        TestDb::Sqlite(pool) => pool
                            .with_ro("test", "partial_meter_baseline")
                            .fetch_one_as(
                                sqlx::query_as(query)
                                    .bind(account_id)
                                    .bind(resolved.monthly_policy_revision as i64),
                            )
                            .await
                            .unwrap(),
                    };
                    assert_eq!(baseline, expected, "{metering:?}");
                }
            }
        }
    }
}

pub async fn test_all_off_resource_reads_do_not_create_monthly_billing_rows(deps: &Deps) {
    use golem_common::model::account_usage::MeteringStatus;
    use golem_registry_service::services::account_usage::ResourceUsageUpdate;
    use golem_service_base::clients::registry::ResourceUsageMetering;
    use golem_service_base::model::auth::AuthCtx;

    let account_id = deps.create_account().await.revision.account_id;
    let plan = deps
        .plan_repo
        .get_by_id(deps.test_plan_id())
        .await
        .unwrap()
        .unwrap();
    let service = deps.account_usage_service();
    let initial = service
        .get_resouce_limits(
            AccountId(account_id),
            ResourceUsageMetering::default(),
            &AuthCtx::System,
        )
        .await
        .unwrap();
    assert_eq!(
        initial.max_memory_per_worker,
        plan.max_memory_per_worker.get()
    );
    let initial_policy = service
        .get_resource_policy(AccountId(account_id), &AuthCtx::System)
        .await
        .unwrap();
    assert_eq!(
        initial_policy.monthly.compute_gcu.metering,
        MeteringStatus::Disabled
    );
    assert_eq!(
        initial_policy.monthly.memory_gb_seconds.metering,
        MeteringStatus::Disabled
    );
    assert_eq!(
        initial_policy.monthly.durable_storage_gb_month.metering,
        MeteringStatus::Disabled
    );
    assert_eq!(
        initial_policy.monthly.ephemeral_storage_gb_month.metering,
        MeteringStatus::Disabled
    );
    let updates = HashMap::from([(
        AccountId(account_id),
        ResourceUsageUpdate {
            period: AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 0,
            monthly_policy_revision: 0,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
            fuel_delta: 0,
            http_call_count_delta: 0,
            rpc_call_count_delta: 0,
            durable_storage_byte_seconds_delta: 0,
            ephemeral_storage_byte_seconds_delta: 0,
            memory_gb_seconds_delta: 0,
            blob_storage_bytes_delta: 0,
            metering: ResourceUsageMetering::default(),
        },
    )]);
    for _ in 0..2 {
        let response = service
            .update_resource_usage(updates.clone(), &AuthCtx::System)
            .await
            .unwrap();
        let limits = response.0.get(&AccountId(account_id)).unwrap();
        assert_eq!(
            limits.max_memory_per_worker,
            plan.max_memory_per_worker.get()
        );
    }
    let policy = service
        .get_resource_policy(AccountId(account_id), &AuthCtx::System)
        .await
        .unwrap();
    assert_eq!(
        policy.monthly.compute_gcu.metering,
        MeteringStatus::Disabled
    );
    assert_eq!(
        policy.monthly.memory_gb_seconds.metering,
        MeteringStatus::Disabled
    );
    assert_eq!(
        policy.monthly.durable_storage_gb_month.metering,
        MeteringStatus::Disabled
    );
    assert_eq!(
        policy.monthly.ephemeral_storage_gb_month.metering,
        MeteringStatus::Disabled
    );
    assert_eq!(policy.monthly.compute_gcu.behavior, None);
    assert_eq!(policy.monthly.memory_gb_seconds.usage, None);

    let period = AccountUsagePeriod::current();
    let (year, month) = if period.month == 12 {
        (period.year + 1, 1)
    } else {
        (period.year, period.month + 1)
    };
    let next_month = SqlDateTime::new(
        jiff::civil::date(year as i16, month as i8, 1)
            .at(0, 0, 0, 0)
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .unwrap()
            .timestamp(),
    );
    let next = deps
        .account_usage_repo
        .get_for_resource_limits(account_id, &next_month, ResourceUsageMetering::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        next.max_memory_per_worker_value,
        plan.max_memory_per_worker.get()
    );

    let query = "SELECT (SELECT COUNT(*) FROM account_monthly_policy_revisions WHERE account_id = $1), (SELECT COUNT(*) FROM account_monthly_policy_attribution WHERE account_id = $1), (SELECT COUNT(*) FROM account_monthly_memory_remainders WHERE account_id = $1), (SELECT COUNT(*) FROM account_monthly_storage_remainders WHERE account_id = $1)";
    let counts: (i64, i64, i64, i64) = match &deps.test_db {
        TestDb::Postgres(pool) => pool
            .with_ro("test", "all_off_billing_rows")
            .fetch_one_as(sqlx::query_as(query).bind(account_id))
            .await
            .unwrap(),
        TestDb::Sqlite(pool) => pool
            .with_ro("test", "all_off_billing_rows")
            .fetch_one_as(sqlx::query_as(query).bind(account_id))
            .await
            .unwrap(),
    };
    assert_eq!(counts, (0, 0, 0, 0));
}

async fn compute_usage_by_revision(deps: &Deps, account_id: Uuid) -> Vec<(i64, i64)> {
    match &deps.test_db {
        TestDb::Postgres(pool) => pool
            .with_ro("test", "compute_usage_by_revision")
            .fetch_all_as(
                sqlx::query_as(
                    "SELECT CAST(revision AS BIGINT), CAST(SUM(compute_fuel_delta) AS BIGINT) FROM account_monthly_policy_attribution WHERE account_id = $1 GROUP BY revision ORDER BY revision",
                )
                .bind(account_id),
            )
            .await
            .unwrap(),
        TestDb::Sqlite(pool) => pool
            .with_ro("test", "compute_usage_by_revision")
            .fetch_all_as(
                sqlx::query_as(
                    "SELECT CAST(revision AS BIGINT), CAST(SUM(compute_fuel_delta) AS BIGINT) FROM account_monthly_policy_attribution WHERE account_id = $1 GROUP BY revision ORDER BY revision",
                )
                .bind(account_id),
            )
            .await
            .unwrap(),
    }
}

async fn fractional_usage_by_revision(deps: &Deps, account_id: Uuid) -> Vec<(i64, i64, i64, i64)> {
    let query = "SELECT CAST(revision AS BIGINT), CAST(SUM(memory_byte_nanoseconds_remainder) AS BIGINT), CAST(SUM(durable_storage_byte_nanoseconds_remainder) AS BIGINT), CAST(SUM(ephemeral_storage_byte_nanoseconds_remainder) AS BIGINT) FROM account_monthly_policy_attribution WHERE account_id = $1 GROUP BY revision ORDER BY revision";
    match &deps.test_db {
        TestDb::Postgres(pool) => pool
            .with_ro("test", "fractional_usage_by_revision")
            .fetch_all_as(sqlx::query_as(query).bind(account_id))
            .await
            .unwrap(),
        TestDb::Sqlite(pool) => pool
            .with_ro("test", "fractional_usage_by_revision")
            .fetch_all_as(sqlx::query_as(query).bind(account_id))
            .await
            .unwrap(),
    }
}

async fn direct_consent_insert_is_rejected(
    deps: &Deps,
    account_id: Uuid,
    revision: i64,
    actor_account_id: Uuid,
    source: &str,
) -> bool {
    let sql = "INSERT INTO account_monthly_usage_mode_transitions (transition_id, account_id, revision, actor_account_id, source, changed_at, previous_mode, new_mode, period_year, period_month, compute_fuel, memory_gb_seconds, durable_storage_byte_seconds, ephemeral_storage_byte_seconds) VALUES ($1, $2, $3, $4, $5, CURRENT_TIMESTAMP, 'hard_limit', 'allow_overage', 2026, 1, 0, 0, 0, 0)";
    match &deps.test_db {
        TestDb::Postgres(pool) => pool
            .with_rw("test", "direct_invalid_consent_insert")
            .execute(
                sqlx::query(sql)
                    .bind(Uuid::new_v4())
                    .bind(account_id)
                    .bind(revision)
                    .bind(actor_account_id)
                    .bind(source),
            )
            .await
            .is_err(),
        TestDb::Sqlite(pool) => pool
            .with_rw("test", "direct_invalid_consent_insert")
            .execute(
                sqlx::query(sql)
                    .bind(Uuid::new_v4())
                    .bind(account_id)
                    .bind(revision)
                    .bind(actor_account_id)
                    .bind(source),
            )
            .await
            .is_err(),
    }
}

pub async fn test_monthly_usage_mode_consent_invariants(deps: &Deps) {
    let mut plan = deps
        .plan_repo
        .get_by_id(deps.test_plan_id())
        .await
        .unwrap()
        .unwrap();
    plan.overage_eligible = true;
    deps.plan_repo.create_or_update(plan).await.unwrap();

    let account_id = deps.create_account().await.revision.account_id;
    assert_eq!(register_current_monthly_policy(deps, account_id).await, 0);
    let other_account_id = deps.create_account().await.revision.account_id;
    assert!(matches!(
        deps.account_usage_repo
            .set_monthly_usage_mode(
                account_id,
                MonthlyUsageMode::AllowOverage,
                account_id,
                MonthlyUsageModeTransitionSource::Administrator,
            )
            .await,
        Err(SetMonthlyUsageModeError::InvalidConsentSource)
    ));
    assert!(matches!(
        deps.account_usage_repo
            .set_monthly_usage_mode(
                account_id,
                MonthlyUsageMode::AllowOverage,
                other_account_id,
                MonthlyUsageModeTransitionSource::Owner,
            )
            .await,
        Err(SetMonthlyUsageModeError::InvalidConsentActor)
    ));

    assert!(
        direct_consent_insert_is_rejected(deps, account_id, 100, account_id, "administrator",)
            .await
    );
    assert!(
        direct_consent_insert_is_rejected(deps, account_id, 101, other_account_id, "owner").await
    );
}

pub async fn test_monthly_usage_attribution_uses_accrual_revision(deps: &Deps) {
    use golem_registry_service::services::account_usage::ResourceUsageUpdate;
    use golem_service_base::clients::registry::ResourceUsageMetering;
    use golem_service_base::model::auth::AuthCtx;

    let mut plan = deps
        .plan_repo
        .get_by_id(deps.test_plan_id())
        .await
        .unwrap()
        .unwrap();
    let plan_id = new_repo_uuid();
    plan.plan_id = plan_id;
    plan.name = format!("USAGE_ATTRIBUTION_{plan_id}");
    plan.monthly_compute_gcu = 2.into();
    plan.overage_eligible = true;
    deps.plan_repo.create_or_update(plan).await.unwrap();

    let account_id = deps.create_account().await.revision.account_id;
    deps.account_service()
        .set_plan(
            AccountId(account_id),
            AccountSetPlan {
                current_revision: AccountRevision::INITIAL,
                plan: PlanId(plan_id),
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();
    assert_eq!(register_current_monthly_policy(deps, account_id).await, 0);
    let mut zero_usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    zero_usage.add_change(UsageType::MonthlyGasLimit, 0);
    deps.account_usage_repo.add(&zero_usage).await.unwrap();
    assert!(
        deps.account_usage_repo
            .get_usage_report(account_id, AccountUsagePeriod::current())
            .await
            .unwrap()
            .as_of
            .is_none()
    );

    record_compute_usage_at_revision(deps, account_id, 0, 1_900_000).await;

    deps.account_usage_repo
        .set_monthly_usage_mode(
            account_id,
            MonthlyUsageMode::AllowOverage,
            account_id,
            MonthlyUsageModeTransitionSource::Owner,
        )
        .await
        .unwrap();
    assert_eq!(register_current_monthly_policy(deps, account_id).await, 1);
    assert_eq!(
        deps.account_usage_repo
            .get_monthly_usage_mode(account_id)
            .await
            .unwrap()
            .unwrap()
            .revision,
        1
    );
    record_compute_usage_at_revision(deps, account_id, 0, 50_000).await;
    record_compute_usage_at_revision(deps, account_id, 1, 100_000).await;

    deps.account_usage_repo
        .set_monthly_usage_mode(
            account_id,
            MonthlyUsageMode::HardLimit,
            account_id,
            MonthlyUsageModeTransitionSource::Owner,
        )
        .await
        .unwrap();
    assert_eq!(register_current_monthly_policy(deps, account_id).await, 2);
    record_compute_usage_at_revision(deps, account_id, 1, 40_000).await;
    record_compute_usage_at_revision(deps, account_id, 2, 50_000).await;

    let mut delayed_update = HashMap::new();
    delayed_update.insert(
        AccountId(account_id),
        ResourceUsageUpdate {
            blob_storage_bytes_delta: 0,
            period: AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 1,
            monthly_policy_revision: 1,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
            fuel_delta: 60_000,
            http_call_count_delta: 0,
            rpc_call_count_delta: 0,
            durable_storage_byte_seconds_delta: 0,
            ephemeral_storage_byte_seconds_delta: 0,
            memory_gb_seconds_delta: 0,
            metering: ResourceUsageMetering::all_enabled(),
        },
    );
    let response = deps
        .account_usage_service()
        .update_resource_usage(delayed_update, &AuthCtx::System)
        .await
        .unwrap();
    let limits = response.0.get(&AccountId(account_id)).unwrap();
    assert_eq!(limits.monthly_usage_mode_revision, 2);

    let mut remainder_update = HashMap::new();
    remainder_update.insert(
        AccountId(account_id),
        ResourceUsageUpdate {
            blob_storage_bytes_delta: 0,
            period: AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 1,
            monthly_policy_revision: 1,
            memory_byte_nanoseconds_remainder: 11,
            durable_storage_byte_nanoseconds_remainder: 22,
            ephemeral_storage_byte_nanoseconds_remainder: 33,
            fuel_delta: 0,
            http_call_count_delta: 0,
            rpc_call_count_delta: 0,
            durable_storage_byte_seconds_delta: 0,
            ephemeral_storage_byte_seconds_delta: 0,
            memory_gb_seconds_delta: 0,
            metering: ResourceUsageMetering::all_enabled(),
        },
    );
    let response = deps
        .account_usage_service()
        .update_resource_usage(remainder_update, &AuthCtx::System)
        .await
        .unwrap();
    let limits = response.0.get(&AccountId(account_id)).unwrap();
    assert_eq!(limits.monthly_usage_mode_revision, 2);

    assert_eq!(
        compute_usage_by_revision(deps, account_id).await,
        vec![(0, 1_950_000), (1, 200_000), (2, 50_000)]
    );
    assert_eq!(
        fractional_usage_by_revision(deps, account_id).await,
        vec![(0, 0, 0, 0), (1, 11, 22, 33), (2, 0, 0, 0)]
    );
    let report = deps
        .account_usage_repo
        .get_usage_report(account_id, AccountUsagePeriod::current())
        .await
        .unwrap();
    assert_eq!(report.compute_fuel, 2_200_000);
    assert_eq!(report.allow_overage_compute_fuel, 150_000);
    let current_period = AccountUsagePeriod::current();
    let next_period = if current_period.month == 12 {
        AccountUsagePeriod {
            year: current_period.year + 1,
            month: 1,
        }
    } else {
        AccountUsagePeriod {
            year: current_period.year,
            month: current_period.month + 1,
        }
    };
    let history = deps
        .account_usage_repo
        .get_usage_history(account_id, next_period, 1)
        .await
        .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].allow_overage_compute_fuel, 150_000);

    deps.account_usage_repo
        .set_monthly_usage_mode(
            account_id,
            MonthlyUsageMode::AllowOverage,
            account_id,
            MonthlyUsageModeTransitionSource::Owner,
        )
        .await
        .unwrap();
    assert_eq!(register_current_monthly_policy(deps, account_id).await, 3);
    record_compute_usage_at_revision(deps, account_id, 2, 10_000).await;
    record_compute_usage_at_revision(deps, account_id, 3, 20_000).await;
    deps.account_usage_repo
        .set_monthly_usage_mode(
            account_id,
            MonthlyUsageMode::HardLimit,
            account_id,
            MonthlyUsageModeTransitionSource::Owner,
        )
        .await
        .unwrap();
    assert_eq!(register_current_monthly_policy(deps, account_id).await, 4);
    record_compute_usage_at_revision(deps, account_id, 3, 30_000).await;
    record_compute_usage_at_revision(deps, account_id, 4, 40_000).await;
    let report = deps
        .account_usage_repo
        .get_usage_report(account_id, AccountUsagePeriod::current())
        .await
        .unwrap();
    assert_eq!(report.compute_fuel, 2_300_000);
    assert_eq!(report.allow_overage_compute_fuel, 200_000);

    let mut future_usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    future_usage.monthly_usage_attribution = Some(MonthlyUsageAttribution {
        policy_revision: 5,
        memory_byte_nanoseconds_remainder: 0,
        durable_storage_byte_nanoseconds_remainder: 0,
        ephemeral_storage_byte_nanoseconds_remainder: 0,
    });
    future_usage.add_change(UsageType::MonthlyGasLimit, 60);
    assert!(deps.account_usage_repo.add(&future_usage).await.is_err());
}

pub async fn test_monthly_policy_revision_tracks_allowance_changes(deps: &Deps) {
    let mut plan = deps
        .plan_repo
        .get_by_id(deps.test_plan_id())
        .await
        .unwrap()
        .unwrap();
    plan.overage_eligible = true;
    deps.plan_repo.create_or_update(plan).await.unwrap();

    let account_id = deps.create_account().await.revision.account_id;
    assert_eq!(register_current_monthly_policy(deps, account_id).await, 0);
    deps.account_usage_repo
        .set_monthly_usage_mode(
            account_id,
            MonthlyUsageMode::AllowOverage,
            account_id,
            MonthlyUsageModeTransitionSource::Owner,
        )
        .await
        .unwrap();
    assert_eq!(register_current_monthly_policy(deps, account_id).await, 1);
    assert_eq!(
        deps.account_usage_repo
            .get_monthly_usage_mode(account_id)
            .await
            .unwrap()
            .unwrap()
            .revision,
        1
    );

    let usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    let included_gcu = usage.monthly_plan_amounts().compute_gcu;
    let included_fuel = usage
        .monthly_policy_snapshot()
        .unwrap()
        .resolved
        .compute_fuel;
    record_compute_usage_at_revision(
        deps,
        account_id,
        1,
        i64::try_from(included_fuel + 100).unwrap(),
    )
    .await;

    deps.account_resource_override_repo
        .set_admin_grant(
            account_id,
            AccountResourceOverrideDimension::MonthlyComputeGcu,
            included_gcu + 1,
            AdminResourceGrantReason::Support,
            None,
            account_id,
        )
        .await
        .unwrap();
    assert_eq!(register_current_monthly_policy(deps, account_id).await, 2);

    deps.account_resource_override_repo
        .clear_admin_grant(
            account_id,
            AccountResourceOverrideDimension::MonthlyComputeGcu,
            account_id,
        )
        .await
        .unwrap();
    assert_eq!(register_current_monthly_policy(deps, account_id).await, 3);
    assert_eq!(
        deps.account_usage_repo
            .get_monthly_usage_mode(account_id)
            .await
            .unwrap()
            .unwrap()
            .revision,
        1
    );

    record_compute_usage_at_revision(deps, account_id, 3, 50).await;
    record_compute_usage_at_revision(deps, account_id, 2, FUEL_PER_GCU as i64).await;

    let report = deps
        .account_usage_repo
        .get_usage_report(account_id, AccountUsagePeriod::current())
        .await
        .unwrap();
    assert_eq!(report.allow_overage_compute_fuel, 250);
}

pub async fn test_billable_excess_preserves_fractional_usage_and_refunds(deps: &Deps) {
    let mut plan = deps
        .plan_repo
        .get_by_id(deps.test_plan_id())
        .await
        .unwrap()
        .unwrap();
    plan.overage_eligible = true;
    deps.plan_repo.create_or_update(plan).await.unwrap();

    let account_id = deps.create_account().await.revision.account_id;
    assert_eq!(register_current_monthly_policy(deps, account_id).await, 0);
    deps.account_usage_repo
        .set_monthly_usage_mode(
            account_id,
            MonthlyUsageMode::AllowOverage,
            account_id,
            MonthlyUsageModeTransitionSource::Owner,
        )
        .await
        .unwrap();
    assert_eq!(register_current_monthly_policy(deps, account_id).await, 1);

    let mut usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    let resolved = usage.monthly_policy_snapshot().unwrap().resolved;
    usage.monthly_usage_attribution = Some(MonthlyUsageAttribution {
        policy_revision: 1,
        memory_byte_nanoseconds_remainder: (BYTE_NANOSECONDS_PER_GB_SECOND / 2) as u64,
        durable_storage_byte_nanoseconds_remainder: 500_000_000,
        ephemeral_storage_byte_nanoseconds_remainder: 500_000_000,
    });
    usage.metering =
        Some(golem_service_base::clients::registry::ResourceUsageMetering::all_enabled());
    usage.add_change(
        UsageType::MonthlyGasLimit,
        i64::try_from(resolved.compute_fuel + 100).unwrap(),
    );
    usage.add_change(
        UsageType::MonthlyMemoryGbSeconds,
        i64::try_from(resolved.memory_gb_seconds).unwrap(),
    );
    usage.add_change(
        UsageType::MonthlyDurableAgentStorageByteSeconds,
        i64::try_from(resolved.durable_storage_byte_seconds).unwrap(),
    );
    usage.add_change(
        UsageType::MonthlyEphemeralStorageByteSeconds,
        i64::try_from(resolved.ephemeral_storage_byte_seconds).unwrap(),
    );
    deps.account_usage_repo.add(&usage).await.unwrap();

    let report = deps
        .account_usage_repo
        .get_usage_report(account_id, AccountUsagePeriod::current())
        .await
        .unwrap();
    assert_eq!(report.allow_overage_compute_fuel, 100);
    assert_eq!(
        report.allow_overage_memory_byte_nanoseconds,
        BYTE_NANOSECONDS_PER_GB_SECOND / 2
    );
    assert_eq!(
        report.allow_overage_durable_storage_byte_nanoseconds,
        500_000_000
    );
    assert_eq!(
        report.allow_overage_ephemeral_storage_byte_nanoseconds,
        500_000_000
    );

    let mut refund = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    refund.monthly_usage_attribution = Some(MonthlyUsageAttribution {
        policy_revision: 1,
        memory_byte_nanoseconds_remainder: (BYTE_NANOSECONDS_PER_GB_SECOND / 2) as u64,
        durable_storage_byte_nanoseconds_remainder: 500_000_000,
        ephemeral_storage_byte_nanoseconds_remainder: 500_000_000,
    });
    refund.metering =
        Some(golem_service_base::clients::registry::ResourceUsageMetering::all_enabled());
    refund.add_change(UsageType::MonthlyGasLimit, -200);
    refund.add_change(UsageType::MonthlyMemoryGbSeconds, -1);
    refund.add_change(UsageType::MonthlyDurableAgentStorageByteSeconds, -1);
    refund.add_change(UsageType::MonthlyEphemeralStorageByteSeconds, -1);
    deps.account_usage_repo.add(&refund).await.unwrap();

    let report = deps
        .account_usage_repo
        .get_usage_report(account_id, AccountUsagePeriod::current())
        .await
        .unwrap();
    assert_eq!(report.allow_overage_compute_fuel, 0);
    assert_eq!(report.allow_overage_memory_byte_nanoseconds, 0);
    assert_eq!(report.allow_overage_durable_storage_byte_nanoseconds, 0);
    assert_eq!(report.allow_overage_ephemeral_storage_byte_nanoseconds, 0);
}

pub async fn test_fractional_memory_attribution_reduces_available_capacity(deps: &Deps) {
    let account_id = deps.create_account().await.revision.account_id;
    assert_eq!(register_current_monthly_policy(deps, account_id).await, 0);
    let date = SqlDateTime::now();
    let before = deps
        .account_usage_repo
        .get(account_id, &date)
        .await
        .unwrap()
        .unwrap();
    let initial_available = before
        .resource_limits(
            golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        )
        .unwrap()
        .monthly_policy
        .available_memory_gb_seconds;

    assert!(initial_available > 0);
    for (index, remainder) in [
        BYTE_NANOSECONDS_PER_GB_SECOND / 2,
        BYTE_NANOSECONDS_PER_GB_SECOND / 2,
    ]
    .into_iter()
    .enumerate()
    {
        let mut usage = deps
            .account_usage_repo
            .get(account_id, &date)
            .await
            .unwrap()
            .unwrap();
        usage.monthly_usage_attribution = Some(MonthlyUsageAttribution {
            policy_revision: 0,
            memory_byte_nanoseconds_remainder: remainder as u64,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
        });
        deps.account_usage_repo.add(&usage).await.unwrap();
        if index == 0 {
            let partial = deps
                .account_usage_repo
                .get(account_id, &date)
                .await
                .unwrap()
                .unwrap()
                .resource_limits(
                    golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
                )
                .unwrap()
                .monthly_policy;
            assert_eq!(partial.available_memory_gb_seconds, initial_available - 1);
            assert_eq!(
                partial.available_memory_byte_nanoseconds_remainder,
                (BYTE_NANOSECONDS_PER_GB_SECOND / 2) as u64
            );
        }
    }

    let after = deps
        .account_usage_repo
        .get(account_id, &date)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.monthly_memory_byte_nanoseconds_remainder, 0);
    let after_policy = after
        .resource_limits(
            golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        )
        .unwrap()
        .monthly_policy;
    assert_eq!(
        after_policy.available_memory_gb_seconds,
        initial_available - 1
    );
    assert_eq!(after_policy.available_memory_byte_nanoseconds_remainder, 0);
}

pub async fn test_total_grouped_usage_reads_monthly_remainders(deps: &Deps) {
    let account_id = deps.create_account().await.revision.account_id;
    assert_eq!(register_current_monthly_policy(deps, account_id).await, 0);
    let date = SqlDateTime::now();
    let mut usage = deps
        .account_usage_repo
        .get(account_id, &date)
        .await
        .unwrap()
        .unwrap();
    assert!(usage.add_change(UsageType::TotalWorkerConnectionCount, 7));
    usage.monthly_usage_attribution = Some(MonthlyUsageAttribution {
        policy_revision: 0,
        memory_byte_nanoseconds_remainder: 125_000_000,
        durable_storage_byte_nanoseconds_remainder: 250_000_000,
        ephemeral_storage_byte_nanoseconds_remainder: 500_000_000,
    });
    deps.account_usage_repo.add(&usage).await.unwrap();

    let usage = deps
        .account_usage_repo
        .get_for_type(account_id, &date, UsageType::TotalWorkerConnectionCount)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(usage.usage(UsageType::TotalWorkerConnectionCount), 7);
    assert_eq!(usage.monthly_memory_byte_nanoseconds_remainder, 125_000_000);
    assert_eq!(
        usage.monthly_durable_storage_byte_nanoseconds_remainder,
        250_000_000
    );
    assert_eq!(
        usage.monthly_ephemeral_storage_byte_nanoseconds_remainder,
        500_000_000
    );
}

pub async fn test_fractional_storage_attribution_reduces_separate_capacities(deps: &Deps) {
    let account_id = deps.create_account().await.revision.account_id;
    assert_eq!(register_current_monthly_policy(deps, account_id).await, 0);
    let date = SqlDateTime::now();
    let before = deps
        .account_usage_repo
        .get(account_id, &date)
        .await
        .unwrap()
        .unwrap();
    let initial_policy = before
        .resource_limits(
            golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        )
        .unwrap()
        .monthly_policy;
    let initial_durable = initial_policy.available_durable_storage_byte_seconds;
    let initial_ephemeral = initial_policy.available_ephemeral_storage_byte_seconds;

    assert!(initial_durable > 0);
    assert!(initial_ephemeral > 0);
    for (index, (durable_remainder, ephemeral_remainder)) in
        [(250_000_000, 600_000_000), (750_000_000, 400_000_000)]
            .into_iter()
            .enumerate()
    {
        let mut usage = deps
            .account_usage_repo
            .get(account_id, &date)
            .await
            .unwrap()
            .unwrap();
        usage.monthly_usage_attribution = Some(MonthlyUsageAttribution {
            policy_revision: 0,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: durable_remainder,
            ephemeral_storage_byte_nanoseconds_remainder: ephemeral_remainder,
        });
        deps.account_usage_repo.add(&usage).await.unwrap();
        if index == 0 {
            let partial_usage = deps
                .account_usage_repo
                .get_with_active_overrides_at(account_id, &date, &SqlDateTime::now())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                partial_usage.monthly_durable_storage_byte_nanoseconds_remainder,
                250_000_000
            );
            assert_eq!(
                partial_usage.monthly_ephemeral_storage_byte_nanoseconds_remainder,
                600_000_000
            );
            let partial = partial_usage
                .resource_limits(
                    golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
                )
                .unwrap()
                .monthly_policy;
            assert_eq!(
                partial.available_durable_storage_byte_seconds,
                initial_durable - 1
            );
            assert_eq!(
                partial.available_durable_storage_byte_nanoseconds_remainder,
                750_000_000
            );
            assert_eq!(
                partial.available_ephemeral_storage_byte_seconds,
                initial_ephemeral - 1
            );
            assert_eq!(
                partial.available_ephemeral_storage_byte_nanoseconds_remainder,
                400_000_000
            );

            let durable = deps
                .account_usage_repo
                .get_for_type(
                    account_id,
                    &date,
                    UsageType::MonthlyDurableAgentStorageByteSeconds,
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                durable.usage(UsageType::MonthlyDurableAgentStorageByteSeconds),
                0
            );
            assert_eq!(
                durable.monthly_durable_storage_byte_nanoseconds_remainder,
                250_000_000
            );

            let ephemeral = deps
                .account_usage_repo
                .get_for_type(
                    account_id,
                    &date,
                    UsageType::MonthlyEphemeralStorageByteSeconds,
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                ephemeral.usage(UsageType::MonthlyEphemeralStorageByteSeconds),
                0
            );
            assert_eq!(
                ephemeral.monthly_ephemeral_storage_byte_nanoseconds_remainder,
                600_000_000
            );
        }
    }

    let after = deps
        .account_usage_repo
        .get(account_id, &date)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.monthly_durable_storage_byte_nanoseconds_remainder, 0);
    assert_eq!(
        after.monthly_ephemeral_storage_byte_nanoseconds_remainder,
        0
    );
    assert_eq!(
        deps.account_usage_repo
            .get_for_type(
                account_id,
                &date,
                UsageType::MonthlyDurableAgentStorageByteSeconds,
            )
            .await
            .unwrap()
            .unwrap()
            .usage(UsageType::MonthlyDurableAgentStorageByteSeconds),
        1
    );
    assert_eq!(
        deps.account_usage_repo
            .get_for_type(
                account_id,
                &date,
                UsageType::MonthlyEphemeralStorageByteSeconds,
            )
            .await
            .unwrap()
            .unwrap()
            .usage(UsageType::MonthlyEphemeralStorageByteSeconds),
        1
    );
    let after_policy = after
        .resource_limits(
            golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        )
        .unwrap()
        .monthly_policy;
    assert_eq!(
        after_policy.available_durable_storage_byte_seconds,
        initial_durable - 1
    );
    assert_eq!(
        after_policy.available_ephemeral_storage_byte_seconds,
        initial_ephemeral - 1
    );
    assert_eq!(
        after_policy.available_durable_storage_byte_nanoseconds_remainder,
        0
    );
    assert_eq!(
        after_policy.available_ephemeral_storage_byte_nanoseconds_remainder,
        0
    );
}

pub async fn test_monthly_usage_mode_baseline_serializes_with_usage_updates(deps: &Deps) {
    let TestDb::Postgres(pool) = &deps.test_db else {
        panic!("this race depends on PostgreSQL row-lock semantics");
    };
    let pool = pool.clone();
    let mut plan = deps
        .plan_repo
        .get_by_id(deps.test_plan_id())
        .await
        .unwrap()
        .unwrap();
    plan.overage_eligible = true;
    deps.plan_repo.create_or_update(plan).await.unwrap();

    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let mut usage = deps
        .account_usage_repo
        .get(account_id, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    usage.add_change(UsageType::MonthlyGasLimit, 11);

    let mut blocker = pool
        .with_rw("test", "block_monthly_usage_mode_transition")
        .begin()
        .await
        .unwrap();
    blocker
        .execute(
            sqlx::query("SELECT account_id FROM accounts WHERE account_id = $1 FOR UPDATE")
                .bind(account_id),
        )
        .await
        .unwrap();

    let transition_task = tokio::spawn({
        let account_usage_repo = deps.account_usage_repo.clone();
        async move {
            account_usage_repo
                .set_monthly_usage_mode(
                    account_id,
                    MonthlyUsageMode::AllowOverage,
                    account_id,
                    MonthlyUsageModeTransitionSource::Owner,
                )
                .await
        }
    });
    wait_for_postgres_lock(&pool, "SELECT account_id").await;

    let usage_task = tokio::spawn({
        let account_usage_repo = deps.account_usage_repo.clone();
        async move { account_usage_repo.add(&usage).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!usage_task.is_finished());
    blocker.commit().await.unwrap();

    let transition = tokio::time::timeout(std::time::Duration::from_secs(5), transition_task)
        .await
        .expect("monthly usage mode transition remained blocked")
        .unwrap()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), usage_task)
        .await
        .expect("usage update remained blocked")
        .unwrap()
        .unwrap();
    assert_eq!(transition.usage_baseline.compute_fuel, 0);
    assert_eq!(
        deps.account_usage_repo
            .get_usage_report(account_id, AccountUsagePeriod::current())
            .await
            .unwrap()
            .compute_fuel,
        11
    );
}

pub async fn test_resource_usage_response_uses_fresh_post_write_policy(deps: &Deps) {
    let TestDb::Postgres(pool) = &deps.test_db else {
        panic!("this race depends on PostgreSQL row-lock semantics");
    };
    let pool = pool.clone();
    let mut plan = deps
        .plan_repo
        .get_by_id(deps.test_plan_id())
        .await
        .unwrap()
        .unwrap();
    plan.overage_eligible = true;
    deps.plan_repo.create_or_update(plan).await.unwrap();

    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let mut blocker = pool
        .with_rw("test", "block_resource_usage_and_mode_transition")
        .begin()
        .await
        .unwrap();
    blocker
        .execute(
            sqlx::query("SELECT account_id FROM accounts WHERE account_id = $1 FOR UPDATE")
                .bind(account_id),
        )
        .await
        .unwrap();

    let transition_task = tokio::spawn({
        let account_usage_repo = deps.account_usage_repo.clone();
        async move {
            account_usage_repo
                .set_monthly_usage_mode(
                    account_id,
                    MonthlyUsageMode::AllowOverage,
                    account_id,
                    MonthlyUsageModeTransitionSource::Owner,
                )
                .await
        }
    });
    wait_for_postgres_locks(&pool, "SELECT account_id", 1).await;

    let update_task = tokio::spawn({
        let account_usage_service = deps.account_usage_service();
        async move {
            account_usage_service
                .update_resource_usage(
                    HashMap::from([(
                        AccountId(account_id),
                        ResourceUsageUpdate {
                            blob_storage_bytes_delta: 0,
                            period: AccountUsagePeriod::current(),
                            monthly_usage_mode_revision: 0,
                            monthly_policy_revision: 0,
                            memory_byte_nanoseconds_remainder: 0,
                            durable_storage_byte_nanoseconds_remainder: 0,
                            ephemeral_storage_byte_nanoseconds_remainder: 0,
                            fuel_delta: 11,
                            http_call_count_delta: 0,
                            rpc_call_count_delta: 0,
                            durable_storage_byte_seconds_delta: 0,
                            ephemeral_storage_byte_seconds_delta: 0,
                            memory_gb_seconds_delta: 0,
                            metering: ResourceUsageMetering::all_enabled(),
                        },
                    )]),
                    &AuthCtx::System,
                )
                .await
        }
    });
    wait_for_postgres_locks(&pool, "SELECT account_id", 2).await;
    blocker.commit().await.unwrap();

    let transition = tokio::time::timeout(std::time::Duration::from_secs(5), transition_task)
        .await
        .expect("monthly usage mode transition remained blocked")
        .unwrap()
        .unwrap();
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), update_task)
        .await
        .expect("resource usage update remained blocked")
        .unwrap()
        .unwrap();

    assert_eq!(transition.revision, 1);
    assert_eq!(
        response
            .0
            .get(&AccountId(account_id))
            .unwrap()
            .monthly_policy
            .mode,
        MonthlyUsageMode::AllowOverage
    );
    assert_eq!(
        response
            .0
            .get(&AccountId(account_id))
            .unwrap()
            .monthly_usage_mode_revision,
        1
    );
    assert_eq!(
        compute_usage_by_revision(deps, account_id).await,
        vec![(0, 11)]
    );
}

pub async fn test_live_policy_excludes_grant_expired_while_waiting_for_account_lock(deps: &Deps) {
    let _cleanup_guard = ADMIN_GRANT_CLEANUP_TEST_LOCK.lock().await;
    let TestDb::Postgres(pool) = &deps.test_db else {
        panic!("this race depends on PostgreSQL row-lock semantics");
    };
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let date = SqlDateTime::now();
    let initial = deps
        .account_usage_repo
        .get_for_resource_limits(account_id, &date, ResourceUsageMetering::all_enabled())
        .await
        .unwrap()
        .unwrap();
    let grant = initial.plan.monthly_compute_gcu.get() + 1;
    deps.account_resource_override_repo
        .set_admin_grant(
            account_id,
            AccountResourceOverrideDimension::MonthlyComputeGcu,
            grant,
            AdminResourceGrantReason::Support,
            None,
            account_id,
        )
        .await
        .unwrap();
    let before_wait = SqlDateTime::now();
    let mut updater = pool
        .with_rw("test", "expire_grant_while_policy_reader_waits")
        .begin()
        .await
        .unwrap();
    updater
        .execute(
            sqlx::query("SELECT account_id FROM accounts WHERE account_id = $1 FOR UPDATE")
                .bind(account_id),
        )
        .await
        .unwrap();
    let reader = tokio::spawn({
        let repo = deps.account_usage_repo.clone();
        let date = date.clone();
        async move {
            repo.get_for_resource_limits(account_id, &date, ResourceUsageMetering::all_enabled())
                .await
        }
    });
    wait_for_postgres_lock(pool, "SELECT account_id").await;
    assert!(!reader.is_finished());
    let expires_at = SqlDateTime::now();
    updater.execute(
        sqlx::query("UPDATE account_resource_overrides SET expires_at = $1 WHERE account_id = $2 AND dimension = 'monthly_compute_gcu' AND source = 'admin_grant'")
            .bind(&expires_at).bind(account_id),
    ).await.unwrap();
    updater.commit().await.unwrap();
    let resolved = tokio::time::timeout(std::time::Duration::from_secs(5), reader)
        .await
        .expect("monthly policy reader remained blocked")
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(resolved.admin_grant_values.monthly_compute_gcu, None);
    assert_eq!(
        resolved.monthly_plan_amounts().compute_gcu,
        initial.plan.monthly_compute_gcu.get()
    );
    assert_eq!(
        resolved.monthly_policy_revision,
        initial.monthly_policy_revision
    );
    let historical = deps
        .account_usage_repo
        .get_with_active_overrides_at(account_id, &date, &before_wait)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        historical.admin_grant_values.monthly_compute_gcu,
        Some(grant)
    );
    let mut cleanup = pool
        .with_rw("test", "remove_expired_grant_fixture")
        .begin()
        .await
        .unwrap();
    cleanup
        .execute(
            sqlx::query("DELETE FROM account_resource_overrides WHERE account_id = $1 AND dimension = 'monthly_compute_gcu' AND source = 'admin_grant'")
                .bind(account_id),
        )
        .await
        .unwrap();
    cleanup.commit().await.unwrap();
}

pub async fn test_monthly_policy_revision_resolves_policy_after_account_lock(deps: &Deps) {
    let TestDb::Postgres(pool) = &deps.test_db else {
        panic!("this race depends on PostgreSQL row-lock semantics");
    };
    let pool = pool.clone();
    let account = deps.create_account().await;
    let account_id = account.revision.account_id;
    let date = SqlDateTime::now();
    let initial = deps
        .account_usage_repo
        .get_for_resource_limits(
            account_id,
            &date,
            golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(initial.monthly_policy_revision, 0);

    let updated_compute_gcu = initial.plan.monthly_compute_gcu.get() + 1;
    let granted_compute_gcu = updated_compute_gcu + 1;
    let mut updater = pool
        .with_rw("test", "update_plan_before_policy_reader_lock")
        .begin()
        .await
        .unwrap();
    updater
        .execute(
            sqlx::query("SELECT account_id FROM accounts WHERE account_id = $1 FOR UPDATE")
                .bind(account_id),
        )
        .await
        .unwrap();
    updater
        .execute(
            sqlx::query(
                "UPDATE plans SET monthly_compute_gcu = $1, overage_eligible = TRUE WHERE plan_id = $2",
            )
                .bind(NumericU64::new(updated_compute_gcu))
                .bind(initial.plan.plan_id),
        )
        .await
        .unwrap();
    updater
        .execute(
            sqlx::query(
                "INSERT INTO account_resource_overrides (account_id, dimension, source, override_value, reason, expires_at, created_by, created_at) VALUES ($1, 'monthly_compute_gcu', 'admin_grant', $2, 'support', NULL, $1, $3)",
            )
            .bind(account_id)
            .bind(NumericU64::new(granted_compute_gcu))
            .bind(&date),
        )
        .await
        .unwrap();
    updater
        .execute(
            sqlx::query(
                "INSERT INTO account_monthly_usage_modes (account_id, mode, revision, changed_by, changed_at) VALUES ($1, 'allow_overage', 1, $1, $2)",
            )
            .bind(account_id)
            .bind(&date),
        )
        .await
        .unwrap();

    let reader = tokio::spawn({
        let account_usage_repo = deps.account_usage_repo.clone();
        async move {
            account_usage_repo
                .get_for_resource_limits(
                    account_id,
                    &date,
                    golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
                )
                .await
        }
    });
    wait_for_postgres_lock(&pool, "SELECT account_id").await;
    assert!(!reader.is_finished());
    updater.commit().await.unwrap();

    let resolved = tokio::time::timeout(std::time::Duration::from_secs(5), reader)
        .await
        .expect("monthly policy reader remained blocked")
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(resolved.monthly_policy_revision, 1);
    assert_eq!(resolved.monthly_usage_mode_revision, 1);
    assert_eq!(resolved.monthly_usage_mode, MonthlyUsageMode::AllowOverage);
    assert_eq!(resolved.plan.monthly_compute_gcu.get(), updated_compute_gcu);
    assert_eq!(
        resolved.admin_grant_values.monthly_compute_gcu,
        Some(granted_compute_gcu)
    );
    assert_eq!(
        resolved.monthly_plan_amounts().compute_gcu,
        granted_compute_gcu
    );
}

pub async fn test_resource_usage_update_uses_declared_period(deps: &Deps) {
    let account = deps.create_account().await;
    let account_id = AccountId(account.revision.account_id);
    let current = AccountUsagePeriod::current();
    let previous = if current.month == 1 {
        AccountUsagePeriod {
            year: current.year - 1,
            month: 12,
        }
    } else {
        AccountUsagePeriod {
            year: current.year,
            month: current.month - 1,
        }
    };

    let response = deps
        .account_usage_service()
        .update_resource_usage(
            HashMap::from([(
                account_id,
                ResourceUsageUpdate {
                    blob_storage_bytes_delta: 0,
                    period: previous,
                    monthly_usage_mode_revision: 0,
                    monthly_policy_revision: 0,
                    memory_byte_nanoseconds_remainder: 0,
                    durable_storage_byte_nanoseconds_remainder: 0,
                    ephemeral_storage_byte_nanoseconds_remainder: 0,
                    fuel_delta: 123,
                    http_call_count_delta: 0,
                    rpc_call_count_delta: 0,
                    durable_storage_byte_seconds_delta: 0,
                    ephemeral_storage_byte_seconds_delta: 0,
                    memory_gb_seconds_delta: 0,
                    metering: ResourceUsageMetering::all_enabled(),
                },
            )]),
            &AuthCtx::System,
        )
        .await
        .unwrap();

    let limits = response.0.get(&account_id).unwrap();
    assert!(limits.usage_update_applied);
    assert_eq!(limits.monthly_policy.period, current);
    assert_eq!(
        deps.account_usage_repo
            .get_usage_report(account_id.0, previous)
            .await
            .unwrap()
            .compute_fuel,
        123
    );
    assert_eq!(
        deps.account_usage_repo
            .get_usage_report(account_id.0, current)
            .await
            .unwrap()
            .compute_fuel,
        0
    );
}

fn compare_created_to_requested_account(
    requested: &AccountRevisionRecord,
    created: &AccountExtRevisionRecord,
) {
    assert!(created.revision.account_id == requested.account_id);
    assert!(created.revision.name == requested.name);
    assert!(created.revision.email == requested.email);
    assert!(created.revision.roles == requested.roles)
}

fn test_account_root_card(account_id: Uuid) -> CardRecord {
    CardRecord::creation(
        CardId(new_repo_uuid()),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        true,
        Some(CardManagedBy::AccountRoot(CardManagedByAccountRoot {
            account_id: golem_common::model::account::AccountId(account_id),
        })),
    )
}

// resolve_agent_type_by_names tests ---------------------------------------------------------------

fn make_test_agent_type(name: &str) -> AgentTypeSchema {
    AgentTypeSchema {
        type_name: AgentTypeName(name.to_string()),
        kind: golem_common::schema::AgentTypeKind::Regular,
        description: format!("Test agent {name}"),
        source_language: String::new(),
        schema: SchemaGraph::empty(),
        constructor: AgentConstructorSchema {
            name: None,
            description: "constructor".to_string(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
        },
        methods: vec![],
        dependencies: vec![],
        mode: AgentMode::Durable,
        serial: true,
        http_mount: None,
        snapshotting: Snapshotting::Disabled(Empty {}),
        config: vec![],
        a2a: None,
    }
}

fn make_http_persistence_agent_types() -> Vec<AgentTypeSchema> {
    let mappings = |pairs: &[(&str, &str)]| {
        FileMapping::compile_list(pairs.iter().copied()).expect("valid persistence mappings")
    };
    let mount = |static_bindings, filesystem_bindings, openapi_provider_method| HttpMountDetails {
        path_prefix: vec![PathSegment::Segment(
            golem_schema::http::PathSegment::Literal(LiteralSegment {
                value: "assets".to_string(),
            }),
        )],
        auth_details: None,
        phantom_agent: false,
        agent_id_binding: None,
        create_route: None,
        cors_options: CorsOptions {
            allowed_patterns: vec![],
        },
        webhook_suffix: vec![],
        static_bindings,
        filesystem_bindings,
        file_response_headers: vec![],
        openapi_provider_method,
    };
    let endpoint = |http_method| HttpEndpointDetails {
        http_method,
        path_suffix: vec![],
        header_vars: vec![],
        query_vars: vec![],
        auth_details: None,
        cors_options: CorsOptions {
            allowed_patterns: vec![],
        },
        mode: None,
        durable_streams: None,
    };
    let router = AgentTypeSchema {
        type_name: AgentTypeName("PersistenceRouter".to_string()),
        kind: AgentTypeKind::HttpRouter,
        description: "Persistence router".to_string(),
        source_language: "test".to_string(),
        schema: SchemaGraph::empty(),
        constructor: AgentConstructorSchema {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters([]),
        },
        methods: vec![
            AgentMethodSchema {
                name: "handle".to_string(),
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::parameters([NamedField::user_supplied(
                    "request",
                    golem_common::schema::agent::http::request_schema(),
                )]),
                output_schema: OutputSchema::Single(Box::new(
                    golem_common::schema::agent::http::response_schema(),
                )),
                http_endpoint: vec![endpoint(HttpMethod::Any(Empty {}))],
                read_only: None,
            },
            AgentMethodSchema {
                name: "describe".to_string(),
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::parameters([]),
                output_schema: OutputSchema::Single(Box::new(SchemaType::string())),
                http_endpoint: vec![],
                read_only: None,
            },
        ],
        dependencies: vec![],
        mode: AgentMode::Ephemeral,
        serial: true,
        http_mount: Some(mount(
            mappings(&[("/logo", "/public/logo.svg"), ("/docs/*", "/site/$1")]),
            vec![],
            Some("describe".to_string()),
        )),
        snapshotting: Snapshotting::Disabled(Empty {}),
        config: vec![],
        a2a: None,
    };
    let mut regular = make_test_agent_type("PersistenceRegular");
    regular.methods.push(AgentMethodSchema {
        name: "literal-any".to_string(),
        description: String::new(),
        prompt_hint: None,
        input_schema: InputSchema::parameters([]),
        output_schema: OutputSchema::Unit,
        http_endpoint: vec![endpoint(HttpMethod::Method(
            golem_schema::http::HttpMethod::Custom(CustomHttpMethod {
                value: "ANY".to_string(),
            }),
        ))],
        read_only: None,
    });
    regular.http_mount = Some(mount(
        vec![],
        mappings(&[
            ("/download/*", "/data/$1"),
            ("/manifest", "/app/manifest.json"),
        ]),
        None,
    ));
    router.validate().expect("router fixture must be valid");
    regular.validate().expect("regular fixture must be valid");
    let mut agents = vec![router, regular.clone()];
    for query in [false, true] {
        let mut selected = regular.clone();
        let name = if query {
            "PersistenceQuery"
        } else {
            "PersistencePath"
        };
        selected.type_name = AgentTypeName(name.to_string());
        let mount = selected.http_mount.as_mut().unwrap();
        let binding = AgentIdBindingDetails {
            name: "instance".to_string(),
        };
        mount.agent_id_binding = Some(if query {
            AgentIdBinding::Query(binding)
        } else {
            mount.path_prefix.push(PathSegment::Segment(
                golem_schema::http::PathSegment::PathVariable(golem_schema::http::PathVariable {
                    variable_name: "instance".to_string(),
                }),
            ));
            AgentIdBinding::Path(binding)
        });
        mount.create_route = Some(vec![PathSegment::Segment(
            golem_schema::http::PathSegment::Literal(LiteralSegment {
                value: format!("create-{}", name.to_kebab_case()),
            }),
        )]);
        selected.validate().expect("ID fixture must be valid");
        agents.push(selected);
    }
    agents
}

pub async fn test_http_agent_metadata_blob_roundtrip(deps: &Deps) {
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let component_name = format!("http-persistence-{}", new_repo_uuid());
    let expected = make_http_persistence_agent_types();
    let component = deps
        .component_repo
        .create(
            env.revision.environment_id,
            &component_name,
            ComponentRevisionRecord {
                component_id: new_repo_uuid(),
                revision_id: 0,
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner.revision.account_id),
                size: 0.into(),
                metadata: Blob::new(ComponentMetadata::from_parts(
                    KnownExports::default(),
                    vec![],
                    expected.clone(),
                    BTreeMap::new(),
                )),
                object_store_key: String::new(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            vec![],
        )
        .await
        .unwrap();

    let stored_component = deps
        .component_repo
        .get_staged_by_id(component.revision.component_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored_component
            .component
            .revision
            .metadata
            .value()
            .agent_types(),
        expected
    );

    let deployment_revision_id = 1;
    let records = expected
        .iter()
        .map(|agent_type| DeploymentRegisteredAgentTypeRecord {
            type_id: None,
            environment_id: env.revision.environment_id,
            deployment_revision_id,
            agent_type_name: agent_type.type_name.0.clone(),
            component_id: component.revision.component_id,
            component_revision_id: component.revision.revision_id,
            component_name: component_name.clone(),
            owner_account_id: owner.revision.account_id,
            owner_account_email: owner.revision.email.clone(),
            webhook_prefix_authority_and_path: None,
            agent_type: Blob::new(agent_type.clone()),
            canonical_agent_type_name: agent_type.type_name.0.to_kebab_case(),
        })
        .collect();
    deps.full_deployment_repo
        .deploy_current(
            DeploymentRevisionCreationRecord {
                environment_id: env.revision.environment_id,
                deployment_revision_id,
                version: "1.0.0".to_string(),
                hash: SqlBlake3Hash::empty(),
                components: vec![DeploymentComponentRevisionRecord {
                    environment_id: env.revision.environment_id,
                    deployment_revision_id,
                    component_id: component.revision.component_id,
                    component_revision_id: component.revision.revision_id,
                }],
                http_api_deployments: vec![],
                mcp_deployments: vec![],
                compiled_routes: vec![],
                compiled_mcp: vec![],
                registered_agent_types: records,
                tool_releases: vec![],
                registered_tools: vec![],
                agent_tool_bindings: vec![],
                mcp_imports: vec![],
                registered_tool_middlewares: vec![],
                tool_declaration_middleware_chains: BTreeMap::new(),
                tool_middleware_releases: vec![],
                universal_tool_middlewares: vec![],
                tool_compatibility_mode: Default::default(),
                published_tool_middlewares: vec![],
                remote_tool_middlewares: vec![],
                environment_tool_middleware_bindings: BTreeMap::new(),
                agent_tool_middleware_bindings: BTreeMap::new(),
                created_agent_secrets: vec![],
                updated_agent_secrets: vec![],
                replaced_agent_secrets: vec![],
                created_resource_definitions: vec![],
                created_retry_policies: vec![],
                user_account_id: owner.revision.account_id,
                new_tool_initial_cards: Default::default(),
            },
            false,
        )
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    let stored_agents = deps
        .full_deployment_repo
        .list_deployment_agent_types(env.revision.environment_id, deployment_revision_id)
        .await
        .unwrap();
    assert_eq!(stored_agents.len(), expected.len());
    for expected_agent in expected {
        let stored = stored_agents
            .iter()
            .find(|stored| stored.agent_type_name == expected_agent.type_name.0)
            .unwrap();
        assert_eq!(stored.agent_type.value(), &expected_agent);
    }
}

fn make_test_tool(name: &str, version: &str) -> Tool {
    Tool {
        version: version.to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![CommandNode {
                name: name.to_string(),
                aliases: Vec::new(),
                doc: Doc::default(),
                http: None,
                globals: Globals::default(),
                subcommands: Vec::new(),
                body: None,
            }],
        },
        schema: SchemaGraph::empty(),
    }
}

pub async fn test_component_delete_rejects_retained_source_references(deps: &Deps) {
    let owner = deps.create_account().await;
    let owner_account_id = owner.revision.account_id;
    let app = deps.create_application(owner_account_id).await;
    let environment = deps.create_env(app.revision.application_id).await;
    let environment_id = environment.revision.environment_id;

    let release_component_name = format!("release-source-{}", new_repo_uuid());
    let release_component = deps
        .component_repo
        .create(
            environment_id,
            &release_component_name,
            ComponentRevisionRecord {
                component_id: new_repo_uuid(),
                revision_id: ComponentRevision::INITIAL.into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner_account_id),
                size: 0.into(),
                metadata: Blob::new(ComponentMetadata::from_parts(
                    KnownExports::default(),
                    Vec::new(),
                    Vec::new(),
                    BTreeMap::new(),
                )),
                object_store_key: String::new(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            Vec::new(),
        )
        .await
        .unwrap();
    let release_source = ToolSource::Component {
        component_id: ComponentId(release_component.revision.component_id),
        component_revision: ComponentRevision::try_from(release_component.revision.revision_id)
            .unwrap(),
        component_name: golem_common::model::component::ComponentName(release_component_name),
    };
    let release_tool = make_test_tool("retained-release", "1.0.0");
    deps.tool_release_repo
        .create(
            ToolReleaseRecord::from_registered_tool(
                &ToolRegistration {
                    shell: false,
                    name: ToolName::try_from("retained-release").unwrap(),
                    deployment_revision: DeploymentRevision::INITIAL,
                    release_id: None,
                    metadata_digest: golem_common::model::tool_release::tool_metadata_digest(
                        TOOL_METADATA_WIT_VERSION,
                        &release_tool,
                    )
                    .unwrap(),
                    definition: release_tool,
                    configuration: ToolDeclarationConfig {
                        tools: Default::default(),
                        provision: ToolProvisionConfig::default(),
                        binding: ToolBindingInput::default(),
                        initial_permissions: Default::default(),
                    },
                    source: release_source,
                    owner_account_id: AccountId(owner_account_id),
                    owner_account_email: golem_common::model::account::AccountEmail::new(
                        owner.revision.email.clone(),
                    ),
                    metadata_version: TOOL_METADATA_WIT_VERSION.to_string(),
                    initial_card: None,
                },
                true,
                AccountId(owner_account_id),
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let release_source_deletion = deps
        .component_repo
        .delete(
            owner_account_id,
            release_component.revision.component_id,
            release_component.revision.revision_id + 1,
        )
        .await;
    let_assert!(Err(ComponentRepoError::ComponentSourceInUse) = release_source_deletion);

    let middleware_component_name = format!("middleware-release-source-{}", new_repo_uuid());
    let middleware_component = deps
        .component_repo
        .create(
            environment_id,
            &middleware_component_name,
            ComponentRevisionRecord {
                component_id: new_repo_uuid(),
                ..release_component.revision.clone()
            }
            .with_updated_hash()
            .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    let middleware_release = ToolMiddlewareReleaseRecord::from_registered_tool_middleware(
        &RegisteredToolMiddleware {
            deployment_revision: DeploymentRevision::INITIAL,
            release_id: None,
            definition: ToolMiddleware {
                name: "retained-middleware-release".to_string(),
                version: "1.0.0".to_string(),
                aliases: Vec::new(),
                doc: Doc::default(),
                skip_on_cache_hit: false,
                parameter_schema: SchemaGraph::empty(),
                scope: ToolMiddlewareScope::Universal,
            },
            provision: ToolProvisionConfig::default(),
            source: ToolMiddlewareSource::Component {
                component_id: ComponentId(middleware_component.revision.component_id),
                component_revision: ComponentRevision::try_from(
                    middleware_component.revision.revision_id,
                )
                .unwrap(),
                component_name: golem_common::model::component::ComponentName(
                    middleware_component_name,
                ),
            },
            owner_account_id: AccountId(owner_account_id),
            owner_account_email: AccountEmail::new(owner.revision.email.clone()),
            metadata_version: TOOL_METADATA_WIT_VERSION.to_string(),
            metadata_digest: Default::default(),
        },
        false,
        AccountId(owner_account_id),
    )
    .unwrap();
    let middleware_release_id = middleware_release.tool_middleware_release_id;
    deps.tool_middleware_release_repo
        .create(middleware_release)
        .await
        .unwrap();
    deps.tool_middleware_release_repo
        .de_publish(middleware_release_id, owner_account_id)
        .await
        .unwrap();

    let middleware_source_deletion = deps
        .component_repo
        .delete(
            owner_account_id,
            middleware_component.revision.component_id,
            middleware_component.revision.revision_id + 1,
        )
        .await;
    let_assert!(Err(ComponentRepoError::ComponentSourceInUse) = middleware_source_deletion);

    let snapshot_component_name = format!("snapshot-source-{}", new_repo_uuid());
    let snapshot_component = deps
        .component_repo
        .create(
            environment_id,
            &snapshot_component_name,
            ComponentRevisionRecord {
                component_id: new_repo_uuid(),
                ..release_component.revision.clone()
            }
            .with_updated_hash()
            .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    deps.full_deployment_repo
        .deploy_current(
            DeploymentRevisionCreationRecord {
                environment_id,
                deployment_revision_id: 1,
                version: "snapshot-retention".to_string(),
                hash: SqlBlake3Hash::empty(),
                components: vec![DeploymentComponentRevisionRecord {
                    environment_id,
                    deployment_revision_id: 1,
                    component_id: snapshot_component.revision.component_id,
                    component_revision_id: snapshot_component.revision.revision_id,
                }],
                http_api_deployments: Vec::new(),
                mcp_deployments: Vec::new(),
                compiled_routes: Vec::new(),
                compiled_mcp: Vec::new(),
                registered_agent_types: Vec::new(),
                tool_releases: Vec::new(),
                registered_tools: Vec::new(),
                agent_tool_bindings: Vec::new(),
                mcp_imports: Vec::new(),
                registered_tool_middlewares: Vec::new(),
                tool_declaration_middleware_chains: BTreeMap::new(),
                tool_middleware_releases: Vec::new(),
                universal_tool_middlewares: Vec::new(),
                tool_compatibility_mode: Default::default(),
                published_tool_middlewares: Vec::new(),
                remote_tool_middlewares: Vec::new(),
                environment_tool_middleware_bindings: Default::default(),
                agent_tool_middleware_bindings: Default::default(),
                created_agent_secrets: Vec::new(),
                updated_agent_secrets: Vec::new(),
                replaced_agent_secrets: Vec::new(),
                created_resource_definitions: Vec::new(),
                created_retry_policies: Vec::new(),
                user_account_id: owner_account_id,
                new_tool_initial_cards: Default::default(),
            },
            false,
        )
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());

    let snapshot_source_deletion = deps
        .component_repo
        .delete(
            owner_account_id,
            snapshot_component.revision.component_id,
            snapshot_component.revision.revision_id + 1,
        )
        .await;
    let_assert!(Err(ComponentRepoError::ComponentSourceInUse) = snapshot_source_deletion);
}

pub async fn test_tool_release_and_grant_repository_contracts(deps: &Deps) {
    let owner = deps.create_account().await;
    let actor = AccountId(owner.revision.account_id);
    let app = deps.create_application(actor.0).await;
    let environment = deps.create_env(app.revision.application_id).await;
    let protected_environment = deps.create_env(app.revision.application_id).await;
    let mutable_grant_environment = deps.create_env(app.revision.application_id).await;
    let component_name = format!("release-component-{}", new_repo_uuid());
    let component = deps
        .component_repo
        .create(
            environment.revision.environment_id,
            &component_name,
            ComponentRevisionRecord {
                component_id: new_repo_uuid(),
                revision_id: ComponentRevision::INITIAL.into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(actor.0),
                size: 0.into(),
                metadata: Blob::new(ComponentMetadata::from_parts(
                    KnownExports::default(),
                    Vec::new(),
                    Vec::new(),
                    BTreeMap::new(),
                )),
                object_store_key: String::new(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            Vec::new(),
        )
        .await
        .unwrap();

    let definition = make_test_tool("phase-one-tool", "1.0.0");
    let component_source = ToolSource::Component {
        component_id: ComponentId(component.revision.component_id),
        component_revision: ComponentRevision::try_from(component.revision.revision_id).unwrap(),
        component_name: golem_common::model::component::ComponentName(component_name.clone()),
    };
    let registered = ToolRegistration {
        shell: false,
        name: ToolName::try_from("phase-one-tool").unwrap(),
        deployment_revision: DeploymentRevision::INITIAL,
        release_id: None,
        definition: definition.clone(),
        configuration: ToolDeclarationConfig {
            tools: Default::default(),
            provision: ToolProvisionConfig::default(),
            binding: ToolBindingInput::default(),
            initial_permissions: Default::default(),
        },
        source: component_source.clone(),
        owner_account_id: actor,
        owner_account_email: golem_common::model::account::AccountEmail::new(
            owner.revision.email.clone(),
        ),
        metadata_version: TOOL_METADATA_WIT_VERSION.to_string(),
        metadata_digest: Default::default(),
        initial_card: None,
    };
    let component_record =
        ToolReleaseRecord::from_registered_tool(&registered, true, actor).unwrap();
    let component_release_id = component_record.tool_release_id;
    let created = deps
        .tool_release_repo
        .create(component_record.clone())
        .await
        .unwrap();
    assert_eq!(created.release, component_record);
    let read = deps
        .tool_release_repo
        .get_by_id(component_release_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        read.release.component_id,
        Some(component.revision.component_id)
    );
    assert_eq!(
        read.release.component_revision,
        Some(component.revision.revision_id)
    );
    assert_eq!(
        read.release.component_name.as_deref(),
        Some(component_name.as_str())
    );
    assert_eq!(read.release.source_kind, TOOL_RELEASE_SOURCE_COMPONENT);

    let protected_component_record = ToolReleaseRecord::from_system_provision(
        actor,
        SystemToolReleaseProvision {
            name: ToolName::try_from("protected-component-tool").unwrap(),
            version: "1.0.0".to_string(),
            source: component_source,
            definition: make_test_tool("protected-component-tool", "1.0.0"),
            metadata_version: TOOL_METADATA_WIT_VERSION.to_string(),
            availability: SystemToolAvailability::Grantable,
        },
        actor,
    )
    .unwrap();
    let protected_component = deps
        .tool_release_repo
        .create(protected_component_record.clone())
        .await
        .unwrap();
    assert_eq!(protected_component.release, protected_component_record);
    assert_eq!(
        protected_component.release.origin,
        TOOL_RELEASE_ORIGIN_PROTECTED_SYSTEM
    );
    assert_eq!(
        protected_component.release.system_availability,
        Some(SYSTEM_TOOL_AVAILABILITY_GRANTABLE)
    );

    let mut invalid_component = component_record.clone();
    invalid_component.tool_release_id = new_repo_uuid();
    invalid_component.tool_version = "invalid-component-fk".to_string();
    invalid_component.component_id = Some(new_repo_uuid());
    assert!(matches!(
        deps.tool_release_repo
            .create(invalid_component.clone())
            .await,
        Err(ToolReleaseRepoError::SourceOwnerMismatch)
    ));
    assert!(
        deps.tool_release_repo
            .get_by_id(invalid_component.tool_release_id)
            .await
            .unwrap()
            .is_none()
    );

    let foreign = deps.create_account().await;
    let foreign_app = deps.create_application(foreign.revision.account_id).await;
    let foreign_env = deps.create_env(foreign_app.revision.application_id).await;
    let foreign_component_name = format!("foreign-tool-source-{}", new_repo_uuid());
    let foreign_component = deps
        .component_repo
        .create(
            foreign_env.revision.environment_id,
            &foreign_component_name,
            ComponentRevisionRecord {
                component_id: new_repo_uuid(),
                revision_id: ComponentRevision::INITIAL.into(),
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(foreign.revision.account_id),
                size: 0.into(),
                metadata: Blob::new(ComponentMetadata::from_parts(
                    KnownExports::default(),
                    Vec::new(),
                    Vec::new(),
                    BTreeMap::new(),
                )),
                object_store_key: String::new(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            Vec::new(),
        )
        .await
        .unwrap();
    let mut wrong_owner = component_record.clone();
    wrong_owner.tool_release_id = new_repo_uuid();
    wrong_owner.tool_version = "foreign-source".to_string();
    wrong_owner.component_id = Some(foreign_component.revision.component_id);
    assert!(matches!(
        deps.tool_release_repo.create(wrong_owner.clone()).await,
        Err(ToolReleaseRepoError::SourceOwnerMismatch)
    ));
    assert!(matches!(
        publish_tool(deps, &wrong_owner).await,
        Err(ToolReleaseRepoError::SourceOwnerMismatch)
    ));

    let host_record = ToolReleaseRecord::from_system_provision(
        actor,
        SystemToolReleaseProvision {
            name: ToolName::try_from("protected-host-tool").unwrap(),
            version: "2.0.0".to_string(),
            source: ToolSource::Host {
                host_tool_id: HostToolId::try_from("phase-one-host".to_string()).unwrap(),
                implementation_version: "host-v1".to_string(),
            },
            definition: make_test_tool("protected-host-tool", "2.0.0"),
            metadata_version: TOOL_METADATA_WIT_VERSION.to_string(),
            availability: SystemToolAvailability::Grantable,
        },
        actor,
    )
    .unwrap();
    let host_release_id = host_record.tool_release_id;
    let host = deps
        .tool_release_repo
        .create(host_record.clone())
        .await
        .unwrap();
    assert_eq!(host.release, host_record);
    assert_eq!(
        deps.tool_release_repo
            .get_by_coordinates(actor.0, "protected-host-tool", "2.0.0")
            .await
            .unwrap()
            .unwrap()
            .release,
        host_record
    );
    let mut protected_without_availability = host_record.clone();
    protected_without_availability.tool_release_id = new_repo_uuid();
    protected_without_availability.tool_name = "protected-without-availability".to_string();
    protected_without_availability.tool_version = "1.0.0".to_string();
    protected_without_availability.system_availability = None;
    assert!(matches!(
        deps.tool_release_repo
            .create(protected_without_availability)
            .await,
        Err(ToolReleaseRepoError::InternalError(_))
    ));

    let invalid_environment_grant = EnvironmentToolGrantRecord::creation(
        EnvironmentId::new(),
        ToolReleaseId(component_release_id),
        false,
        false,
        false,
        actor,
    );
    assert!(matches!(
        deps.environment_tool_grant_repo
            .create(invalid_environment_grant)
            .await,
        Err(EnvironmentToolGrantRepoError::InternalError(_))
    ));
    let invalid_release_grant = EnvironmentToolGrantRecord::creation(
        EnvironmentId(environment.revision.environment_id),
        ToolReleaseId::new(),
        false,
        false,
        false,
        actor,
    );
    assert!(matches!(
        deps.environment_tool_grant_repo
            .create(invalid_release_grant)
            .await,
        Err(EnvironmentToolGrantRepoError::ConcurrentModification)
    ));

    let mut mutable_release = component_record.clone();
    mutable_release.tool_release_id = new_repo_uuid();
    mutable_release.tool_version = "mutable-1.0.0".to_string();
    mutable_release.immutable = false;
    deps.tool_release_repo
        .create(mutable_release.clone())
        .await
        .unwrap();
    let mut loose_revision = mutable_grant_environment.revision.clone();
    loose_revision.revision_id += 1;
    loose_revision.version_check = false;
    loose_revision.audit = DeletableRevisionAuditFields::new(actor.0);
    let loose_environment = deps.environment_repo.update(loose_revision).await.unwrap();
    let mutable_grant = EnvironmentToolGrantRecord::creation(
        EnvironmentId(mutable_grant_environment.revision.environment_id),
        ToolReleaseId(mutable_release.tool_release_id),
        false,
        false,
        false,
        actor,
    );
    deps.environment_tool_grant_repo
        .create(mutable_grant.clone())
        .await
        .unwrap();

    let mut strict_revision = loose_environment.revision.clone();
    strict_revision.revision_id += 1;
    strict_revision.version_check = true;
    strict_revision.audit = DeletableRevisionAuditFields::new(actor.0);
    assert!(matches!(
        deps.environment_repo.update(strict_revision).await,
        Err(EnvironmentRepoError::MutableToolGrantsInVersionCheckedEnvironment)
    ));
    assert!(
        !deps
            .environment_repo
            .get_by_id(mutable_grant_environment.revision.environment_id, false)
            .await
            .unwrap()
            .unwrap()
            .revision
            .version_check
    );

    assert!(
        deps.environment_tool_grant_repo
            .delete(mutable_grant.environment_tool_grant_id, actor.0, false)
            .await
            .unwrap()
    );
    deps.environment_repo
        .update({
            let mut revision = loose_environment.revision.clone();
            revision.revision_id += 1;
            revision.version_check = true;
            revision.audit = DeletableRevisionAuditFields::new(actor.0);
            revision
        })
        .await
        .unwrap();
    assert!(
        deps.environment_tool_grant_repo
            .restore(
                mutable_grant.environment_tool_grant_id,
                mutable_grant.environment_id,
                mutable_grant.tool_release_id,
                actor.0,
                false,
                None,
            )
            .await
            .unwrap()
            .is_none()
    );

    assert!(matches!(
        deps.environment_tool_grant_repo
            .create(EnvironmentToolGrantRecord::creation(
                EnvironmentId(protected_environment.revision.environment_id),
                ToolReleaseId(mutable_release.tool_release_id),
                false,
                false,
                false,
                actor,
            ))
            .await,
        Err(EnvironmentToolGrantRepoError::ConcurrentModification)
    ));

    let ordinary_grant = EnvironmentToolGrantRecord::creation(
        EnvironmentId(environment.revision.environment_id),
        ToolReleaseId(component_release_id),
        false,
        true,
        false,
        actor,
    );
    let ordinary_grant_id = ordinary_grant.environment_tool_grant_id;
    deps.environment_tool_grant_repo
        .create(ordinary_grant.clone())
        .await
        .unwrap();

    assert!(
        deps.environment_tool_grant_repo
            .delete(ordinary_grant_id, actor.0, false)
            .await
            .unwrap()
    );
    assert!(
        deps.environment_tool_grant_repo
            .get_by_id(ordinary_grant_id, false)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        deps.environment_tool_grant_repo
            .get_by_id(ordinary_grant_id, true)
            .await
            .unwrap()
            .is_some()
    );
    assert!(matches!(
        deps.environment_tool_grant_repo
            .create(EnvironmentToolGrantRecord::creation(
                EnvironmentId(environment.revision.environment_id),
                ToolReleaseId(component_release_id),
                false,
                false,
                false,
                actor,
            ))
            .await,
        Err(EnvironmentToolGrantRepoError::GrantAlreadyExists)
    ));
    let restored_grant = deps
        .environment_tool_grant_repo
        .restore(
            ordinary_grant_id,
            ordinary_grant.environment_id,
            ordinary_grant.tool_release_id,
            actor.0,
            true,
            Some(true),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(restored_grant.automatic);
    assert!(restored_grant.follow_coordinates);
    let pinned_automatic_grant = deps
        .environment_tool_grant_repo
        .set_management(
            ordinary_grant_id,
            ordinary_grant.environment_id,
            ordinary_grant.tool_release_id,
            actor.0,
            true,
            false,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(pinned_automatic_grant.automatic);
    assert!(!pinned_automatic_grant.follow_coordinates);
    let administrator_managed_grant = deps
        .environment_tool_grant_repo
        .set_management(
            ordinary_grant_id,
            ordinary_grant.environment_id,
            ordinary_grant.tool_release_id,
            actor.0,
            false,
            false,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!administrator_managed_grant.automatic);
    assert!(!administrator_managed_grant.follow_coordinates);
    let retained_administrator_managed_grant = deps
        .environment_tool_grant_repo
        .set_management(
            ordinary_grant_id,
            ordinary_grant.environment_id,
            ordinary_grant.tool_release_id,
            actor.0,
            true,
            true,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!retained_administrator_managed_grant.automatic);
    assert!(!retained_administrator_managed_grant.follow_coordinates);
    assert!(
        !deps
            .environment_tool_grant_repo
            .delete(ordinary_grant_id, actor.0, true)
            .await
            .unwrap()
    );
    assert!(
        deps.environment_tool_grant_repo
            .delete(ordinary_grant_id, actor.0, false)
            .await
            .unwrap()
    );
    let automatically_restored_administrator_tombstone = deps
        .environment_tool_grant_repo
        .restore(
            ordinary_grant_id,
            ordinary_grant.environment_id,
            ordinary_grant.tool_release_id,
            actor.0,
            true,
            Some(true),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(automatically_restored_administrator_tombstone.automatic);
    assert!(automatically_restored_administrator_tombstone.follow_coordinates);
    assert!(
        automatically_restored_administrator_tombstone
            .grant_deleted_at
            .is_none()
    );
    assert!(
        deps.environment_tool_grant_repo
            .delete(ordinary_grant_id, actor.0, false)
            .await
            .unwrap()
    );
    let restored_administrator_managed_grant = deps
        .environment_tool_grant_repo
        .restore(
            ordinary_grant_id,
            ordinary_grant.environment_id,
            ordinary_grant.tool_release_id,
            actor.0,
            false,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!restored_administrator_managed_grant.automatic);
    assert!(restored_administrator_managed_grant.follow_coordinates);

    let mut protected_grant = EnvironmentToolGrantRecord::creation(
        EnvironmentId(protected_environment.revision.environment_id),
        ToolReleaseId(host_release_id),
        true,
        true,
        false,
        actor,
    );
    let protected_grant_id = protected_grant.environment_tool_grant_id;
    protected_grant.audit = protected_grant.audit.into_deletion(actor.0);
    deps.environment_tool_grant_repo
        .create(protected_grant)
        .await
        .unwrap();
    assert!(
        deps.environment_tool_grant_repo
            .get_by_id(protected_grant_id, false)
            .await
            .unwrap()
            .is_none()
    );
    let restored_protected_grant = deps
        .environment_tool_grant_repo
        .restore_protected(
            protected_grant_id,
            protected_environment.revision.environment_id,
            host_release_id,
            AccountId::SYSTEM.0,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(restored_protected_grant.protected);
    assert!(restored_protected_grant.grant_deleted_at.is_none());
    assert!(
        !deps
            .environment_tool_grant_repo
            .delete(protected_grant_id, actor.0, false)
            .await
            .unwrap()
    );
    assert!(
        deps.environment_tool_grant_repo
            .set_management(
                protected_grant_id,
                protected_environment.revision.environment_id,
                host_release_id,
                actor.0,
                false,
                true,
            )
            .await
            .unwrap()
            .is_none()
    );

    let de_published = deps
        .tool_release_repo
        .de_publish(component_release_id, actor.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        de_published.release.lifecycle,
        TOOL_RELEASE_LIFECYCLE_DE_PUBLISHED
    );
    assert!(
        deps.environment_tool_grant_repo
            .get_by_id(ordinary_grant_id, false)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        deps.environment_tool_grant_repo
            .get_by_id(protected_grant_id, false)
            .await
            .unwrap()
            .is_some()
    );
    assert!(matches!(
        deps.tool_release_repo.create(component_record).await,
        Err(ToolReleaseRepoError::CoordinateAlreadyExists)
    ));

    let restored = deps
        .tool_release_repo
        .restore(component_release_id, actor.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored.release.lifecycle, TOOL_RELEASE_LIFECYCLE_PUBLISHED);
    assert!(
        deps.environment_tool_grant_repo
            .get_by_id(ordinary_grant_id, false)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        deps.environment_tool_grant_repo
            .get_by_id(ordinary_grant_id, true)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        deps.tool_release_repo
            .de_publish(host_release_id, actor.0)
            .await
            .unwrap()
            .is_none()
    );
}

async fn publish_tool_middleware(
    deps: &Deps,
    record: &ToolMiddlewareReleaseRecord,
) -> Result<
    golem_registry_service::repo::model::tool_middleware_release::ToolMiddlewareReleaseWithOwnerRecord,
    ToolMiddlewareReleaseRepoError,
>{
    match &deps.test_db {
        TestDb::Postgres(pool) => {
            pool.with_tx_err("test", "publish_tool_middleware", |tx| {
                let record = record.clone();
                async move {
                    DbToolMiddlewareReleaseRepo::<PostgresPool>::create_or_restore_within_transaction(
                        tx, &record,
                    ).await
                }
                .boxed()
            })
            .await
        }
        TestDb::Sqlite(pool) => {
            pool.with_tx_err("test", "publish_tool_middleware", |tx| {
                let record = record.clone();
                async move {
                    DbToolMiddlewareReleaseRepo::<SqlitePool>::create_or_restore_within_transaction(
                        tx, &record,
                    ).await
                }
                .boxed()
            })
            .await
        }
    }
}

async fn publish_tool(
    deps: &Deps,
    record: &ToolReleaseRecord,
) -> Result<
    golem_registry_service::repo::model::tool_release::ToolReleaseWithOwnerRecord,
    ToolReleaseRepoError,
> {
    match &deps.test_db {
        TestDb::Postgres(pool) => {
            pool.with_tx_err("test", "publish_tool", |tx| {
                let record = record.clone();
                async move {
                    DbToolReleaseRepo::<PostgresPool>::create_or_restore_within_transaction(
                        tx, &record,
                    )
                    .await
                }
                .boxed()
            })
            .await
        }
        TestDb::Sqlite(pool) => {
            pool.with_tx_err("test", "publish_tool", |tx| {
                let record = record.clone();
                async move {
                    DbToolReleaseRepo::<SqlitePool>::create_or_restore_within_transaction(
                        tx, &record,
                    )
                    .await
                }
                .boxed()
            })
            .await
        }
    }
}

pub async fn test_tool_middleware_release_and_grant_repository_contracts(deps: &Deps) {
    let owner = deps.create_account().await;
    let actor = AccountId(owner.revision.account_id);
    let app = deps.create_application(actor.0).await;
    let environment = deps.create_env(app.revision.application_id).await;
    let strict_environment = deps.create_env(app.revision.application_id).await;
    let protected_environment = deps.create_env(app.revision.application_id).await;
    let environment = {
        let mut revision = environment.revision;
        revision.revision_id += 1;
        revision.version_check = false;
        revision.audit = DeletableRevisionAuditFields::new(actor.0);
        deps.environment_repo.update(revision).await.unwrap()
    };
    let strict_environment = {
        let mut revision = strict_environment.revision;
        revision.revision_id += 1;
        revision.version_check = false;
        revision.audit = DeletableRevisionAuditFields::new(actor.0);
        deps.environment_repo.update(revision).await.unwrap()
    };
    let protected_environment = {
        let mut revision = protected_environment.revision;
        revision.revision_id += 1;
        revision.version_check = false;
        revision.audit = DeletableRevisionAuditFields::new(actor.0);
        deps.environment_repo.update(revision).await.unwrap()
    };
    let component_name = format!("middleware-component-{}", new_repo_uuid());
    let component_id = new_repo_uuid();
    let component = deps
        .component_repo
        .create(
            environment.revision.environment_id,
            &component_name,
            ComponentRevisionRecord {
                component_id,
                revision_id: 0,
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(actor.0),
                size: 0.into(),
                metadata: Blob::new(ComponentMetadata::from_parts(
                    KnownExports::default(),
                    Vec::new(),
                    Vec::new(),
                    BTreeMap::new(),
                )),
                object_store_key: String::new(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            Vec::new(),
        )
        .await
        .unwrap();
    deps.component_repo
        .update(
            ComponentRevisionRecord {
                revision_id: 1,
                ..component.revision.clone()
            }
            .with_updated_hash()
            .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();

    let definition = ToolMiddleware {
        name: "audit-middleware".to_string(),
        version: "1.0.0".to_string(),
        aliases: vec!["audit".to_string()],
        doc: Doc::default(),
        skip_on_cache_hit: false,
        parameter_schema: SchemaGraph::empty(),
        scope: ToolMiddlewareScope::Universal,
    };
    let registered = |revision: i64, definition: ToolMiddleware| RegisteredToolMiddleware {
        deployment_revision: DeploymentRevision::INITIAL,
        release_id: None,
        definition,
        provision: ToolProvisionConfig::default(),
        source: ToolMiddlewareSource::Component {
            component_id: ComponentId(component_id),
            component_revision: ComponentRevision::try_from(revision).unwrap(),
            component_name: golem_common::model::component::ComponentName(component_name.clone()),
        },
        owner_account_id: actor,
        owner_account_email: AccountEmail::new(owner.revision.email.clone()),
        metadata_version: TOOL_METADATA_WIT_VERSION.to_string(),
        metadata_digest: Default::default(),
    };
    let original = ToolMiddlewareReleaseRecord::from_registered_tool_middleware(
        &registered(0, definition.clone()),
        false,
        actor,
    )
    .unwrap();
    let original_id = original.tool_middleware_release_id;
    let created = deps
        .tool_middleware_release_repo
        .create(original.clone())
        .await
        .unwrap();
    assert_eq!(created.release, original);
    assert_eq!(
        created.release.metadata_digest,
        tool_middleware_metadata_digest(TOOL_METADATA_WIT_VERSION, &definition)
            .unwrap()
            .into()
    );

    // Identical publication metadata is a no-op even when deployment code moved.
    let code_only = ToolMiddlewareReleaseRecord::from_registered_tool_middleware(
        &registered(1, definition.clone()),
        false,
        actor,
    )
    .unwrap();
    let no_op = publish_tool_middleware(deps, &code_only).await.unwrap();
    assert_eq!(no_op.release.tool_middleware_release_id, original_id);
    assert_eq!(no_op.release.component_revision, Some(0));
    assert_eq!(code_only.component_revision, Some(1));

    let following = EnvironmentToolMiddlewareGrantRecord::creation(
        EnvironmentId(environment.revision.environment_id),
        ToolMiddlewareReleaseId(original_id),
        false,
        true,
        true,
        actor,
    );
    let following_id = following.environment_tool_middleware_grant_id;
    deps.environment_tool_middleware_grant_repo
        .create(following)
        .await
        .unwrap();
    let pinned = EnvironmentToolMiddlewareGrantRecord::creation(
        EnvironmentId(strict_environment.revision.environment_id),
        ToolMiddlewareReleaseId(original_id),
        false,
        false,
        false,
        actor,
    );
    let pinned_id = pinned.environment_tool_middleware_grant_id;
    deps.environment_tool_middleware_grant_repo
        .create(pinned)
        .await
        .unwrap();

    let mut changed_definition = definition.clone();
    changed_definition.aliases.push("trace".to_string());
    let changed = ToolMiddlewareReleaseRecord::from_registered_tool_middleware(
        &registered(1, changed_definition.clone()),
        false,
        actor,
    )
    .unwrap();
    let changed_id = changed.tool_middleware_release_id;
    let superseding = publish_tool_middleware(deps, &changed).await.unwrap();
    assert_eq!(superseding.release.tool_middleware_release_id, changed_id);
    assert_eq!(
        deps.tool_middleware_release_repo
            .get_by_id(original_id)
            .await
            .unwrap()
            .unwrap()
            .release
            .lifecycle,
        MIDDLEWARE_RELEASE_LIFECYCLE_SUPERSEDED
    );
    assert_eq!(
        deps.environment_tool_middleware_grant_repo
            .get_by_id(following_id, false)
            .await
            .unwrap()
            .unwrap()
            .release
            .release
            .tool_middleware_release_id,
        changed_id
    );
    assert_eq!(
        deps.environment_tool_middleware_grant_repo
            .get_by_id(pinned_id, false)
            .await
            .unwrap()
            .unwrap()
            .release
            .release
            .tool_middleware_release_id,
        original_id
    );
    assert!(
        deps.environment_tool_middleware_grant_repo
            .delete(pinned_id, actor.0, false)
            .await
            .unwrap()
    );

    let mut strict_revision = strict_environment.revision.clone();
    strict_revision.revision_id += 1;
    strict_revision.version_check = true;
    strict_revision.audit = DeletableRevisionAuditFields::new(actor.0);
    deps.environment_repo.update(strict_revision).await.unwrap();

    let strict_release = ToolMiddlewareReleaseRecord::from_registered_tool_middleware(
        &registered(
            1,
            ToolMiddleware {
                version: "strict-follow".to_string(),
                ..definition.clone()
            },
        ),
        true,
        actor,
    )
    .unwrap();
    deps.tool_middleware_release_repo
        .create(strict_release.clone())
        .await
        .unwrap();
    deps.environment_tool_middleware_grant_repo
        .create(EnvironmentToolMiddlewareGrantRecord::creation(
            EnvironmentId(strict_environment.revision.environment_id),
            ToolMiddlewareReleaseId(strict_release.tool_middleware_release_id),
            false,
            true,
            true,
            actor,
        ))
        .await
        .unwrap();
    let strict_changed = ToolMiddlewareReleaseRecord::from_registered_tool_middleware(
        &registered(
            1,
            ToolMiddleware {
                aliases: vec!["strict-changed".to_string()],
                version: "strict-follow".to_string(),
                ..definition.clone()
            },
        ),
        false,
        actor,
    )
    .unwrap();
    assert!(matches!(
        publish_tool_middleware(deps, &strict_changed).await,
        Err(ToolMiddlewareReleaseRepoError::ImmutableConflict)
    ));

    let mutable = ToolMiddlewareReleaseRecord::from_registered_tool_middleware(
        &registered(
            1,
            ToolMiddleware {
                version: "mutable".to_string(),
                ..definition.clone()
            },
        ),
        false,
        actor,
    )
    .unwrap();
    deps.tool_middleware_release_repo
        .create(mutable.clone())
        .await
        .unwrap();
    assert!(matches!(
        deps.environment_tool_middleware_grant_repo
            .create(EnvironmentToolMiddlewareGrantRecord::creation(
                EnvironmentId(strict_environment.revision.environment_id),
                ToolMiddlewareReleaseId(mutable.tool_middleware_release_id),
                false,
                false,
                false,
                actor,
            ))
            .await,
        Err(EnvironmentToolMiddlewareGrantRepoError::ConcurrentModification)
    ));

    assert!(
        deps.environment_tool_middleware_grant_repo
            .delete(following_id, actor.0, true)
            .await
            .unwrap()
    );
    let restored = deps
        .environment_tool_middleware_grant_repo
        .restore(
            following_id,
            environment.revision.environment_id,
            changed_id,
            actor.0,
            true,
            Some(false),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(restored.automatic);
    assert!(!restored.follow_coordinates);
    let manual = deps
        .environment_tool_middleware_grant_repo
        .set_management(
            following_id,
            environment.revision.environment_id,
            changed_id,
            actor.0,
            false,
            false,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!manual.automatic);
    assert!(
        !deps
            .environment_tool_middleware_grant_repo
            .delete(following_id, actor.0, true)
            .await
            .unwrap()
    );

    let mut protected = EnvironmentToolMiddlewareGrantRecord::creation(
        EnvironmentId(protected_environment.revision.environment_id),
        ToolMiddlewareReleaseId(changed_id),
        true,
        true,
        false,
        actor,
    );
    protected.environment_tool_middleware_grant_id = new_repo_uuid();
    protected.audit = protected.audit.into_deletion(actor.0);
    let protected_id = protected.environment_tool_middleware_grant_id;
    deps.environment_tool_middleware_grant_repo
        .create(protected)
        .await
        .unwrap();
    assert!(
        deps.environment_tool_middleware_grant_repo
            .restore_protected(
                protected_id,
                protected_environment.revision.environment_id,
                changed_id,
                AccountId::SYSTEM.0,
            )
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        !deps
            .environment_tool_middleware_grant_repo
            .delete(protected_id, actor.0, false)
            .await
            .unwrap()
    );

    let de_published = deps
        .tool_middleware_release_repo
        .de_publish(changed_id, actor.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        de_published.release.lifecycle,
        MIDDLEWARE_RELEASE_LIFECYCLE_DE_PUBLISHED
    );
    assert!(
        deps.environment_tool_middleware_grant_repo
            .get_by_id(following_id, false)
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        publish_tool_middleware(deps, &changed).await,
        Err(ToolMiddlewareReleaseRepoError::DePublishedConflict)
    ));
    let republished = deps
        .tool_middleware_release_repo
        .restore(changed_id, actor.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        republished.release.lifecycle,
        MIDDLEWARE_RELEASE_LIFECYCLE_PUBLISHED
    );

    let foreign = deps.create_account().await;
    let foreign_app = deps.create_application(foreign.revision.account_id).await;
    let foreign_env = deps.create_env(foreign_app.revision.application_id).await;
    let foreign_component = deps
        .component_repo
        .create(
            foreign_env.revision.environment_id,
            &format!("foreign-{}", new_repo_uuid()),
            ComponentRevisionRecord {
                component_id: new_repo_uuid(),
                ..component.revision.clone()
            },
            Vec::new(),
        )
        .await
        .unwrap();
    let mut wrong_owner = changed.clone();
    wrong_owner.tool_middleware_release_id = new_repo_uuid();
    wrong_owner.middleware_version = "foreign-source".to_string();
    wrong_owner.component_id = Some(foreign_component.revision.component_id);
    assert!(matches!(
        deps.tool_middleware_release_repo
            .create(wrong_owner.clone())
            .await,
        Err(ToolMiddlewareReleaseRepoError::SourceOwnerMismatch)
    ));
    assert!(matches!(
        publish_tool_middleware(deps, &wrong_owner).await,
        Err(ToolMiddlewareReleaseRepoError::SourceOwnerMismatch)
    ));
}

pub async fn test_deployment_tool_snapshot_and_rollback(deps: &Deps) {
    use golem_common::model::mcp_import::{
        McpImportAuthInput, McpImportBasicAuth, McpImportCredential, McpImportDeployment,
    };
    use golem_registry_service::repo::model::deployment::{
        DeploymentMcpImportCreationRecord, DeploymentMcpImportRecord,
    };

    let owner = deps.create_account().await;
    let owner_account_id = owner.revision.account_id;
    let owner_account_email = owner.revision.email.clone();
    let app = deps.create_application(owner_account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let environment_id = env.revision.environment_id;
    let component_name = format!("tool-component-{}", new_repo_uuid());
    let initial_component_revision = ComponentRevisionRecord {
        component_id: new_repo_uuid(),
        revision_id: 0,
        hash: SqlBlake3Hash::empty(),
        audit: DeletableRevisionAuditFields::new(owner_account_id),
        size: 0.into(),
        metadata: Blob::new(ComponentMetadata::from_parts(
            KnownExports::default(),
            Vec::new(),
            Vec::new(),
            BTreeMap::new(),
        )),
        object_store_key: String::new(),
        binary_hash: SqlBlake3Hash::empty(),
        package_metadata: None,
    };
    let component = deps
        .component_repo
        .create(
            environment_id,
            &component_name,
            initial_component_revision.clone(),
            Vec::new(),
        )
        .await
        .unwrap();
    let component_id = component.revision.component_id;
    let component_revision_id = component.revision.revision_id;
    let agent_type_name = format!("Agent{}", new_repo_uuid().simple());

    let import_input = |revision: i64, index: u32| McpImportDeployment {
        url: format!("http://upstream-{index}.example/revision-{revision}/mcp"),
        auth: match index {
            0 => Some(McpImportAuthInput {
                bearer: Some(format!("private-token-{revision}")),
                basic: None,
            }),
            1 => Some(McpImportAuthInput {
                bearer: None,
                basic: Some(McpImportBasicAuth {
                    user: "test-user".into(),
                    password: format!("private-password-{revision}"),
                }),
            }),
            _ => None,
        },
        security_scheme: (index == 2)
            .then(|| golem_common::model::security_scheme::SecuritySchemeName("test-oauth".into())),
        prefix: Some(format!("source-{index}")),
        include: (index == 0).then(Vec::new),
        exclude: None,
        version: None,
        initial_card: None,
    };

    let deployment_creation = |deployment_revision_id: i64,
                               component_revision_id: i64,
                               version: &str,
                               tools: Vec<Tool>,
                               published_tool: Option<&str>,
                               immutable_release: bool| {
        let deployment_revision = DeploymentRevision::try_from(deployment_revision_id).unwrap();
        let source = ToolSource::Component {
            component_id: ComponentId(component_id),
            component_revision: ComponentRevision::try_from(component_revision_id).unwrap(),
            component_name: golem_common::model::component::ComponentName(component_name.clone()),
        };
        let mut registered_tools = tools
            .into_iter()
            .map(|definition| ToolRegistration {
                shell: false,
                name: ToolName::try_from(definition.name().unwrap()).unwrap(),
                deployment_revision,
                release_id: None,
                metadata_digest: golem_common::model::tool_release::tool_metadata_digest(
                    TOOL_METADATA_WIT_VERSION,
                    &definition,
                )
                .unwrap(),
                definition,
                configuration: ToolDeclarationConfig {
                    tools: Default::default(),
                    provision: ToolProvisionConfig::default(),
                    binding: ToolBindingInput::default(),
                    initial_permissions: Default::default(),
                },
                source: source.clone(),
                owner_account_id: AccountId(owner_account_id),
                owner_account_email: golem_common::model::account::AccountEmail::new(
                    owner_account_email.clone(),
                ),
                metadata_version: TOOL_METADATA_WIT_VERSION.to_string(),
                initial_card: None,
            })
            .collect::<Vec<_>>();
        let tool_releases = published_tool
            .map(|published_name| {
                let registered_tool = registered_tools
                    .iter_mut()
                    .find(|tool| tool.definition.name() == Some(published_name))
                    .unwrap();
                let release = ToolReleaseRecord::from_registered_tool(
                    registered_tool,
                    immutable_release,
                    AccountId(owner_account_id),
                )
                .unwrap();
                registered_tool.release_id = Some(ToolReleaseId(release.tool_release_id));
                release
            })
            .into_iter()
            .collect::<Vec<_>>();
        let alpha_name = ToolName::try_from("alpha").unwrap();
        let agent_tool_bindings = registered_tools
            .iter()
            .find(|tool| tool.definition.name() == Some(alpha_name.as_str()))
            .map(|tool| {
                DeploymentAgentToolBindingRecord::from_model(
                    EnvironmentId(environment_id),
                    CompiledToolBinding {
                        deployment_revision,
                        release_id: tool.release_id,
                        owner: ToolBindingOwner::AgentType {
                            agent_type_name: AgentTypeName(agent_type_name.clone()),
                        },
                        tool_name: alpha_name,
                        version: tool.definition.version.clone(),
                        metadata_version: tool.metadata_version.clone(),
                        metadata_digest: tool.metadata_digest,
                        account_id: AccountId(owner_account_id),
                        account_email: golem_common::model::account::AccountEmail::new(
                            owner_account_email.clone(),
                        ),
                        parameters: NormalizedJsonValue::new(serde_json::json!({
                            "revision": deployment_revision_id
                        })),
                        config_keys_readable: Default::default(),
                        secret_keys_readable: SecretKeyScope::All,
                        secret_keys_revealable: SecretKeyScope::All,
                        filesystem_access: golem_common::model::tool::ToolFilesystemAccess::Unset,
                        source,
                        shell: false,
                    },
                )
            })
            .into_iter()
            .collect();
        let registered_tools = registered_tools
            .into_iter()
            .map(|tool| {
                let published = tool.definition.name() == published_tool;
                DeploymentRegisteredToolRecord::from_model(
                    EnvironmentId(environment_id),
                    tool,
                    published,
                    None,
                )
            })
            .collect();

        let middleware_definition = |name: &str| ToolMiddleware {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            aliases: vec![format!("{name}-alias")],
            doc: Doc::default(),
            skip_on_cache_hit: false,
            parameter_schema: SchemaGraph::empty(),
            scope: ToolMiddlewareScope::Universal,
        };
        let registered_middleware = |name: &str| {
            let definition = middleware_definition(name);
            RegisteredToolMiddleware {
                deployment_revision,
                release_id: None,
                metadata_digest: tool_middleware_metadata_digest(
                    TOOL_METADATA_WIT_VERSION,
                    &definition,
                )
                .unwrap(),
                definition,
                provision: ToolProvisionConfig::default(),
                source: ToolMiddlewareSource::Component {
                    component_id: ComponentId(component_id),
                    component_revision: ComponentRevision::try_from(component_revision_id).unwrap(),
                    component_name: golem_common::model::component::ComponentName(
                        component_name.clone(),
                    ),
                },
                owner_account_id: AccountId(owner_account_id),
                owner_account_email: AccountEmail::new(owner_account_email.clone()),
                metadata_version: TOOL_METADATA_WIT_VERSION.to_string(),
            }
        };
        let installation = |name: &str, sequence: i64, filesystem_access| {
            let concrete = |key: &str| {
                SecretKeyScope::Keys(BTreeSet::from([CanonicalAgentSecretPath(vec![
                    key.to_string(),
                ])]))
            };
            let (secret_keys_readable, secret_keys_revealable) = match sequence {
                1 => (None, None),
                2 => (
                    Some(SecretKeyScope::All),
                    Some(SecretKeyScope::Keys(BTreeSet::new())),
                ),
                3 => (
                    Some(SecretKeyScope::Keys(BTreeSet::new())),
                    Some(concrete("environment-revealable")),
                ),
                4 => (Some(concrete("agent-readable")), Some(SecretKeyScope::All)),
                _ => unreachable!(),
            };
            ToolMiddlewareInstallation {
                name: ToolMiddlewareName::try_from(name).unwrap(),
                version: Some("1.0.0".to_string()),
                parameters: NormalizedJsonValue::new(serde_json::json!({ "sequence": sequence })),
                account: Some(AccountEmail::new(owner_account_email.clone())),
                secret_keys_readable,
                secret_keys_revealable,
                filesystem_access,
            }
        };
        let (
            registered_tool_middlewares,
            tool_declaration_middleware_chains,
            tool_middleware_releases,
            universal_tool_middlewares,
            published_tool_middlewares,
            remote_tool_middlewares,
            environment_tool_middleware_bindings,
            agent_tool_middleware_bindings,
            tool_compatibility_mode,
        ) = if deployment_revision_id == 1 {
            let mut published = registered_middleware("audit-u");
            let mut remote = registered_middleware("remote-r");
            let published_release = ToolMiddlewareReleaseRecord::from_registered_tool_middleware(
                &published,
                true,
                AccountId(owner_account_id),
            )
            .unwrap();
            let remote_release = ToolMiddlewareReleaseRecord::from_registered_tool_middleware(
                &remote,
                true,
                AccountId(owner_account_id),
            )
            .unwrap();
            published.release_id = Some(ToolMiddlewareReleaseId(
                published_release.tool_middleware_release_id,
            ));
            remote.release_id = Some(ToolMiddlewareReleaseId(
                remote_release.tool_middleware_release_id,
            ));
            let universal = vec![
                installation("audit-u", 1, ToolFilesystemAccess::Allowed),
                installation("audit-u", 2, ToolFilesystemAccess::Denied),
            ];
            let alpha = ToolName::try_from("alpha").unwrap();
            let environment_bindings = BTreeMap::from([
                (
                    alpha.clone(),
                    ToolBindingInput {
                        config_keys_readable: ConfigKeyScope::Keys(BTreeSet::from([
                            CanonicalAgentConfigPath(vec!["public".to_string()]),
                        ])),
                        middleware: Some(vec![installation(
                            "remote-r",
                            3,
                            ToolFilesystemAccess::Unset,
                        )]),
                        middleware_merge_mode: None,
                        ..Default::default()
                    },
                ),
                (
                    ToolName::try_from("explicit-default-environment").unwrap(),
                    ToolBindingInput::default(),
                ),
            ]);
            let agent_bindings = BTreeMap::from([(
                AgentTypeName(agent_type_name.clone()),
                BTreeMap::from([
                    (
                        alpha.clone(),
                        ToolBindingInput {
                            secret_keys_readable: SecretKeyScope::Keys(BTreeSet::from([
                                CanonicalAgentSecretPath(vec!["token".to_string()]),
                                CanonicalAgentSecretPath(vec!["visible".to_string()]),
                            ])),
                            secret_keys_revealable: SecretKeyScope::Keys(BTreeSet::from([
                                CanonicalAgentSecretPath(vec!["visible".to_string()]),
                            ])),
                            middleware: Some(vec![installation(
                                "audit-u",
                                4,
                                ToolFilesystemAccess::Allowed,
                            )]),
                            middleware_merge_mode: Some(ToolMiddlewareMergeMode::Replace),
                            ..Default::default()
                        },
                    ),
                    (
                        ToolName::try_from("list-omitted").unwrap(),
                        ToolBindingInput {
                            middleware: None,
                            middleware_merge_mode: Some(ToolMiddlewareMergeMode::Append),
                            ..Default::default()
                        },
                    ),
                    (
                        ToolName::try_from("list-empty").unwrap(),
                        ToolBindingInput {
                            middleware: Some(Vec::new()),
                            middleware_merge_mode: Some(ToolMiddlewareMergeMode::Replace),
                            ..Default::default()
                        },
                    ),
                    (
                        ToolName::try_from("scope-only").unwrap(),
                        ToolBindingInput {
                            config_keys_readable: ConfigKeyScope::Keys(BTreeSet::new()),
                            ..Default::default()
                        },
                    ),
                    (
                        ToolName::try_from("explicit-default-agent").unwrap(),
                        ToolBindingInput::default(),
                    ),
                ]),
            )]);
            let effective_definition = make_test_tool("alpha", "1.0.0");
            let chain =
                golem_common::model::tool_middleware::CompiledToolDeclarationMiddlewareChain {
                    deployment_revision,
                    tool_name: alpha.clone(),
                    effective_definition: effective_definition.clone(),
                    occurrences: vec![CompiledToolMiddlewareOccurrence {
                        middleware: published.clone(),
                        parameters: TypedSchemaValue::new(
                            published.definition.parameter_schema.clone(),
                            SchemaValue::Record { fields: Vec::new() },
                        ),
                        provision: ToolProvisionConfig::default(),
                        config_keys_readable: Default::default(),
                        secret_keys_readable: SecretKeyScope::All,
                        secret_keys_revealable: SecretKeyScope::All,
                        filesystem_access: ToolFilesystemAccess::Allowed,
                        expected_definition: None,
                        presented_definition: None,
                        next_effective_definition: effective_definition,
                        compatibility: None,
                    }],
                };
            (
                vec![published, remote],
                BTreeMap::from([(alpha, chain)]),
                vec![published_release, remote_release],
                universal,
                vec![ToolMiddlewareName::try_from("audit-u").unwrap()],
                vec![ToolMiddlewareName::try_from("remote-r").unwrap()],
                environment_bindings,
                agent_bindings,
                golem_common::schema::tool::compatibility::ToolCompatibilityMode::Nominal,
            )
        } else {
            (
                Vec::new(),
                BTreeMap::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Default::default(),
                Default::default(),
                Default::default(),
            )
        };

        DeploymentRevisionCreationRecord {
            environment_id,
            deployment_revision_id,
            version: version.to_string(),
            hash: SqlBlake3Hash::empty(),
            components: vec![DeploymentComponentRevisionRecord {
                environment_id,
                deployment_revision_id,
                component_id,
                component_revision_id,
            }],
            http_api_deployments: Vec::new(),
            mcp_deployments: Vec::new(),
            compiled_routes: Vec::new(),
            compiled_mcp: Vec::new(),
            registered_agent_types: vec![DeploymentRegisteredAgentTypeRecord {
                type_id: None,
                environment_id,
                deployment_revision_id,
                agent_type_name: agent_type_name.clone(),
                component_id,
                component_revision_id,
                component_name: component_name.clone(),
                owner_account_id,
                owner_account_email: owner_account_email.clone(),
                webhook_prefix_authority_and_path: None,
                agent_type: Blob::new(make_test_agent_type(&agent_type_name)),
                canonical_agent_type_name: agent_type_name.to_kebab_case(),
            }],
            tool_releases,
            registered_tools,
            agent_tool_bindings,
            mcp_imports: if deployment_revision_id <= 2 {
                (0..12)
                    .rev()
                    .map(|index| {
                        let (import, credential) = import_input(deployment_revision_id, index)
                            .into_parts(EnvironmentId(environment_id))
                            .unwrap();
                        DeploymentMcpImportCreationRecord {
                            deployment: DeploymentMcpImportRecord {
                                environment_id,
                                deployment_revision_id,
                                import_index: i64::from(index),
                                import_hash: import.hash().unwrap().into(),
                                import_config: Blob::new(import),
                            },
                            inline_credential: credential.map(Blob::new),
                            new_initial_card: None,
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            },
            registered_tool_middlewares,
            tool_declaration_middleware_chains,
            tool_middleware_releases,
            universal_tool_middlewares,
            tool_compatibility_mode,
            published_tool_middlewares,
            remote_tool_middlewares,
            environment_tool_middleware_bindings,
            agent_tool_middleware_bindings,
            created_agent_secrets: Vec::new(),
            updated_agent_secrets: Vec::new(),
            replaced_agent_secrets: Vec::new(),
            created_resource_definitions: Vec::new(),
            created_retry_policies: Vec::new(),
            user_account_id: owner_account_id,
            new_tool_initial_cards: Default::default(),
        }
    };

    let first_creation = deployment_creation(
        1,
        component_revision_id,
        "1.0.0",
        vec![
            make_test_tool("zeta", "1.0.0"),
            make_test_tool("alpha", "1.0.0"),
        ],
        Some("zeta"),
        true,
    );
    let expected_universal_middlewares = first_creation.universal_tool_middlewares.clone();
    let expected_environment_middleware_bindings =
        first_creation.environment_tool_middleware_bindings.clone();
    let expected_agent_middleware_bindings = first_creation.agent_tool_middleware_bindings.clone();
    deps.full_deployment_repo
        .deploy_current(first_creation, false)
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    deps.full_deployment_repo
        .deploy_current(
            deployment_creation(
                2,
                component_revision_id,
                "2.0.0",
                vec![make_test_tool("alpha", "2.0.0")],
                None,
                true,
            ),
            false,
        )
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());

    let exact_first_state: golem_common::model::tool::ToolDeploymentState = deps
        .full_deployment_repo
        .get_tool_deployment_state(environment_id, 1)
        .await
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    let exact_second_state: golem_common::model::tool::ToolDeploymentState = deps
        .full_deployment_repo
        .get_tool_deployment_state(environment_id, 2)
        .await
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    let alpha = ToolName::try_from("alpha").unwrap();
    let agent_type = AgentTypeName(agent_type_name.clone());
    for (revision, snapshot) in [(1, &exact_first_state), (2, &exact_second_state)] {
        let expected = (0..12)
            .map(|index| {
                import_input(revision, index)
                    .into_parts(EnvironmentId(environment_id))
                    .unwrap()
                    .0
            })
            .collect::<Vec<_>>();
        assert_eq!(snapshot.mcp_imports, expected);
        let serialized = desert_rust::serialize_to_byte_vec(snapshot).unwrap();
        for secret in [b"private-token".as_slice(), b"private-password".as_slice()] {
            assert!(
                !serialized
                    .windows(secret.len())
                    .any(|bytes| bytes == secret)
            );
        }
        assert_eq!(
            deps.full_deployment_repo
                .get_deployment_mcp_import_credential(environment_id, revision, 0)
                .await
                .unwrap(),
            Some(McpImportCredential::Bearer {
                token: format!("private-token-{revision}"),
            })
        );
        assert_eq!(
            deps.full_deployment_repo
                .get_deployment_mcp_import_credential(environment_id, revision, 1)
                .await
                .unwrap(),
            Some(McpImportCredential::Basic {
                user: "test-user".into(),
                password: format!("private-password-{revision}"),
            })
        );
    }
    for (env, revision, index) in [
        (environment_id, 1, 2),
        (environment_id, 1, 3),
        (environment_id, 1, 12),
        (environment_id, 999, 0),
        (new_repo_uuid(), 1, 0),
    ] {
        assert!(
            deps.full_deployment_repo
                .get_deployment_mcp_import_credential(env, revision, index)
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(exact_first_state.deployment_revision.get(), 1);
    assert_eq!(
        exact_first_state.tool_middleware_configuration,
        golem_common::model::tool_middleware::ToolMiddlewareConfiguration {
            universal: expected_universal_middlewares.clone(),
            compatibility_mode:
                golem_common::schema::tool::compatibility::ToolCompatibilityMode::Nominal,
            environment_bindings: expected_environment_middleware_bindings.clone(),
        }
    );
    assert_eq!(
        exact_second_state.tool_middleware_configuration,
        golem_common::model::tool_middleware::ToolMiddlewareConfiguration::default()
    );
    assert!(
        exact_first_state.tool_bindings[&ToolBindingOwner::AgentType {
            agent_type_name: agent_type.clone()
        }]
            .contains(&alpha)
    );
    assert_eq!(exact_second_state.deployment_revision.get(), 2);
    assert!(
        exact_second_state.tool_bindings[&ToolBindingOwner::AgentType {
            agent_type_name: agent_type.clone()
        }]
            .contains(&alpha)
    );
    assert!(
        deps.full_deployment_repo
            .get_tool_deployment_state(environment_id, 999)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        deps.full_deployment_repo
            .get_tool_deployment_state(new_repo_uuid(), 1)
            .await
            .unwrap()
            .is_none()
    );

    let first_revision = deps
        .full_deployment_repo
        .list_deployment_registered_tools(environment_id, 1)
        .await
        .unwrap();
    assert_eq!(
        first_revision
            .iter()
            .map(|tool| tool.tool_name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "zeta"]
    );
    let exact_alpha: RegisteredTool = deps
        .full_deployment_repo
        .get_deployment_registered_tool(environment_id, 1, "alpha")
        .await
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(exact_alpha.registration.deployment_revision.get(), 1);
    assert_eq!(exact_alpha.registration.definition.version, "1.0.0");
    assert_eq!(
        exact_alpha.registration.metadata_version,
        TOOL_METADATA_WIT_VERSION
    );
    let published_zeta = deps
        .tool_release_repo
        .get_by_coordinates(owner_account_id, "zeta", "1.0.0")
        .await
        .unwrap()
        .unwrap();
    let exact_zeta: RegisteredTool = deps
        .full_deployment_repo
        .get_deployment_registered_tool(environment_id, 1, "zeta")
        .await
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(
        exact_zeta.registration.release_id,
        Some(ToolReleaseId(published_zeta.release.tool_release_id))
    );
    let first_summary: DeploymentSummary = deps
        .full_deployment_repo
        .get_deployment_identity(environment_id, 1)
        .await
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(
        first_summary.published_tools,
        vec![ToolName::try_from("zeta").unwrap()]
    );
    assert!(first_summary.remote_tools.is_empty());
    assert_eq!(
        first_summary
            .mcp_imports
            .iter()
            .map(|entry| entry.index)
            .collect::<Vec<_>>(),
        (0..12).collect::<Vec<_>>()
    );
    for entry in &first_summary.mcp_imports {
        assert_eq!(
            entry.hash,
            exact_first_state.mcp_imports[entry.index as usize]
                .hash()
                .unwrap()
        );
    }
    let first_identity = deps
        .full_deployment_repo
        .get_deployment_identity(environment_id, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        first_identity.identity.middleware.environment_bindings,
        expected_environment_middleware_bindings
    );
    assert_eq!(
        first_identity.identity.middleware.agent_bindings,
        expected_agent_middleware_bindings
    );
    let first_plan = first_identity.identity.into_plan(None).unwrap();
    let (mut expected_environment_binding_inputs, mut expected_agent_binding_inputs) =
        diff::tool_middleware_binding_inputs(
            &expected_environment_middleware_bindings,
            &expected_agent_middleware_bindings,
        );
    expected_environment_binding_inputs.remove(alpha.as_str());
    expected_agent_binding_inputs
        .get_mut(&agent_type_name)
        .unwrap()
        .remove(alpha.as_str());
    let expected_middleware = (
        ["audit-u".to_string()].into_iter().collect::<BTreeSet<_>>(),
        expected_universal_middlewares.clone(),
        golem_common::schema::tool::compatibility::ToolCompatibilityMode::Nominal,
        expected_environment_binding_inputs,
        expected_agent_binding_inputs,
    );
    let assert_middleware_roundtrip = |actual: &diff::Deployment| {
        assert_eq!(actual.published_tool_middlewares, expected_middleware.0);
        assert_eq!(actual.remote_tool_middleware_deployments.len(), 1);
        assert_eq!(
            actual
                .remote_tool_middleware_deployments
                .keys()
                .next()
                .unwrap(),
            "remote-r"
        );
        assert_eq!(actual.universal_tool_middlewares, expected_middleware.1);
        assert_eq!(actual.tool_compatibility_mode, expected_middleware.2);
        assert_eq!(
            actual.environment_tool_middleware_bindings,
            expected_middleware.3
        );
        assert_eq!(actual.agent_tool_middleware_bindings, expected_middleware.4);
    };
    let first_plan_diffable = first_plan.to_diffable();
    let first_summary_diffable = first_summary.to_diffable();
    assert_middleware_roundtrip(&first_plan_diffable);
    assert_middleware_roundtrip(&first_summary_diffable);

    let services = environment_service_deps(deps);
    let environment = services
        .environment_service
        .get(EnvironmentId(environment_id), false, &AuthCtx::System)
        .await
        .unwrap();
    services
        .environment_service
        .update(
            environment.id,
            EnvironmentUpdate {
                current_revision: environment.revision,
                name: None,
                compatibility_check: None,
                tool_compatibility_mode: Some(
                    golem_common::schema::tool::compatibility::ToolCompatibilityMode::StrictEquality,
                ),
                version_check: None,
                security_overrides: None,
            },
            &AuthCtx::System,
        )
        .await
        .unwrap();
    let retained_snapshot = deps
        .full_deployment_repo
        .get_deployment_identity(environment_id, 1)
        .await
        .unwrap()
        .unwrap()
        .identity
        .into_plan(None)
        .unwrap();
    assert_eq!(
        retained_snapshot.deployment_hash,
        first_plan_diffable.hash().unwrap()
    );
    assert_middleware_roundtrip(&retained_snapshot.to_diffable());

    let mut expected_snapshot_projection = first_plan_diffable.clone();
    expected_snapshot_projection.environment_tool_middleware_bindings =
        expected_middleware.3.clone();
    expected_snapshot_projection.agent_tool_middleware_bindings = expected_middleware.4.clone();
    assert_eq!(
        expected_snapshot_projection.hash().unwrap(),
        first_summary_diffable.hash().unwrap()
    );
    let mut changed_middleware = first_plan_diffable.clone();
    changed_middleware.universal_tool_middlewares[1].parameters =
        NormalizedJsonValue::new(serde_json::json!({ "sequence": 99 }));
    assert_ne!(
        changed_middleware.hash().unwrap(),
        first_plan_diffable.hash().unwrap()
    );

    let current: golem_common::model::tool::ToolDeploymentState = deps
        .full_deployment_repo
        .get_current_tool_deployment_state(environment_id)
        .await
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(current.deployment_revision.get(), 2);
    assert_eq!(current.mcp_imports, exact_second_state.mcp_imports);
    assert_eq!(
        current.registered_tools[&ToolName::try_from("alpha").unwrap()]
            .registration
            .definition
            .version,
        "2.0.0"
    );
    assert_eq!(
        current.registered_tools[&ToolName::try_from("alpha").unwrap()]
            .registration
            .metadata_version,
        TOOL_METADATA_WIT_VERSION
    );
    assert!(
        current.tool_bindings[&ToolBindingOwner::AgentType {
            agent_type_name: AgentTypeName(agent_type_name.clone())
        }]
            .contains(&ToolName::try_from("alpha").unwrap())
    );

    let updated_component_revision_id = component_revision_id + 1;
    deps.component_repo
        .update(
            ComponentRevisionRecord {
                revision_id: updated_component_revision_id,
                ..initial_component_revision.clone()
            }
            .with_updated_hash()
            .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    deps.full_deployment_repo
        .set_current_deployment_current(owner_account_id, environment_id, 1)
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    let rolled_back: golem_common::model::tool::ToolDeploymentState = deps
        .full_deployment_repo
        .get_active_tool_deployment_state_by_component_revision(
            &environment_id,
            &component_id,
            component_revision_id,
        )
        .await
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(rolled_back.deployment_revision.get(), 1);
    assert_eq!(
        rolled_back.registered_tools[&ToolName::try_from("alpha").unwrap()]
            .registration
            .definition
            .version,
        "1.0.0"
    );
    assert_eq!(rolled_back.mcp_imports, exact_first_state.mcp_imports);
    let staged_after_component_update = deps
        .full_deployment_repo
        .get_staged_identity(environment_id)
        .await
        .unwrap()
        .to_diffable()
        .unwrap();
    assert_middleware_roundtrip(&staged_after_component_update);
    assert_eq!(
        staged_after_component_update.published_tools,
        ["zeta".to_string()].into_iter().collect()
    );
    assert!(staged_after_component_update.remote_tools.is_empty());
    assert_eq!(staged_after_component_update.mcp_imports.len(), 12);
    for (index, import) in exact_first_state.mcp_imports.iter().enumerate() {
        assert_eq!(
            staged_after_component_update.mcp_imports[&index.to_string()]
                .hash()
                .unwrap(),
            import.hash().unwrap()
        );
    }

    deps.full_deployment_repo
        .deploy_current(
            deployment_creation(
                3,
                updated_component_revision_id,
                "3.0.0",
                vec![
                    make_test_tool("alpha", "3.0.0"),
                    make_test_tool("zeta", "1.0.0"),
                ],
                Some("zeta"),
                true,
            ),
            false,
        )
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());

    let latest_for_component: golem_common::model::tool::ToolDeploymentState = deps
        .full_deployment_repo
        .get_active_tool_deployment_state_by_component_revision(
            &environment_id,
            &component_id,
            component_revision_id,
        )
        .await
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(latest_for_component.deployment_revision.get(), 2);
    assert_eq!(
        latest_for_component.mcp_imports,
        exact_second_state.mcp_imports
    );
    let latest_for_updated_component: golem_common::model::tool::ToolDeploymentState = deps
        .full_deployment_repo
        .get_active_tool_deployment_state_by_component_revision(
            &environment_id,
            &component_id,
            updated_component_revision_id,
        )
        .await
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(latest_for_updated_component.deployment_revision.get(), 3);
    assert!(latest_for_updated_component.mcp_imports.is_empty());
    let republished_zeta =
        &latest_for_updated_component.registered_tools[&ToolName::try_from("zeta").unwrap()];
    assert_eq!(
        republished_zeta.registration.release_id,
        Some(ToolReleaseId(published_zeta.release.tool_release_id))
    );
    assert!(matches!(
        &republished_zeta.registration.source,
        ToolSource::Component {
            component_revision,
            ..
        } if *component_revision == ComponentRevision::try_from(updated_component_revision_id).unwrap()
    ));
    let remote_definition = make_test_tool("remote-search", "1.0.0");
    let remote_source = ToolSource::Component {
        component_id: ComponentId(component_id),
        component_revision: ComponentRevision::try_from(component_revision_id).unwrap(),
        component_name: golem_common::model::component::ComponentName(component_name.clone()),
    };
    let mut remote_registered_tool = ToolRegistration {
        shell: false,
        name: ToolName::try_from("remote-search").unwrap(),
        deployment_revision: DeploymentRevision::try_from(4_i64).unwrap(),
        release_id: None,
        definition: remote_definition.clone(),
        configuration: ToolDeclarationConfig {
            tools: Default::default(),
            provision: ToolProvisionConfig {
                config: NormalizedJsonValue::new(serde_json::json!({ "consumer": true })),
                ..ToolProvisionConfig::default()
            },
            binding: ToolBindingInput {
                parameters: NormalizedJsonValue::new(serde_json::json!({ "baseline": "remote" })),
                ..ToolBindingInput::default()
            },
            initial_permissions: Default::default(),
        },
        source: remote_source.clone(),
        owner_account_id: AccountId(owner_account_id),
        owner_account_email: golem_common::model::account::AccountEmail::new(
            owner_account_email.clone(),
        ),
        metadata_version: TOOL_METADATA_WIT_VERSION.to_string(),
        metadata_digest: golem_common::model::tool_release::tool_metadata_digest(
            TOOL_METADATA_WIT_VERSION,
            &remote_definition,
        )
        .unwrap(),
        initial_card: None,
    };
    let remote_release = ToolReleaseRecord::from_registered_tool(
        &remote_registered_tool,
        true,
        AccountId(owner_account_id),
    )
    .unwrap();
    let remote_release_id = ToolReleaseId(remote_release.tool_release_id);
    deps.tool_release_repo.create(remote_release).await.unwrap();
    remote_registered_tool.release_id = Some(remote_release_id);
    let remote_binding = CompiledToolBinding {
        deployment_revision: DeploymentRevision::try_from(4_i64).unwrap(),
        release_id: Some(remote_release_id),
        owner: ToolBindingOwner::AgentType {
            agent_type_name: AgentTypeName(agent_type_name.clone()),
        },
        tool_name: ToolName::try_from("remote-search").unwrap(),
        version: "1.0.0".to_string(),
        metadata_version: TOOL_METADATA_WIT_VERSION.to_string(),
        metadata_digest: remote_registered_tool.metadata_digest,
        account_id: AccountId(owner_account_id),
        account_email: remote_registered_tool.owner_account_email.clone(),
        parameters: NormalizedJsonValue::new(serde_json::json!({ "limit": 10 })),
        config_keys_readable: Default::default(),
        secret_keys_readable: SecretKeyScope::All,
        secret_keys_revealable: SecretKeyScope::All,
        filesystem_access: golem_common::model::tool::ToolFilesystemAccess::Unset,
        source: remote_source,
        shell: false,
    };
    let mut remote_deployment = deployment_creation(
        4,
        updated_component_revision_id,
        "4.0.0",
        Vec::new(),
        None,
        true,
    );
    let remote_hash = diff::remote_tool_deployments(
        [remote_registered_tool.clone()],
        [remote_binding.clone()],
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeSet::new(),
    )
    .unwrap()["remote-search"]
        .hash()
        .unwrap();
    remote_deployment.registered_tools = vec![DeploymentRegisteredToolRecord::from_model(
        EnvironmentId(environment_id),
        remote_registered_tool.clone(),
        false,
        Some(remote_hash),
    )];
    remote_deployment.agent_tool_bindings = vec![DeploymentAgentToolBindingRecord::from_model(
        EnvironmentId(environment_id),
        remote_binding,
    )];
    deps.full_deployment_repo
        .deploy_current(remote_deployment, false)
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());

    let remote_state: golem_common::model::tool::ToolDeploymentState = deps
        .full_deployment_repo
        .get_tool_deployment_state(environment_id, 4)
        .await
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(
        remote_state.registered_tools[&ToolName::try_from("remote-search").unwrap()].registration,
        remote_registered_tool
    );
    let remote_id =
        remote_state.registered_tools[&ToolName::try_from("remote-search").unwrap()].type_id;
    let remote_allocation = deps
        .full_deployment_repo
        .get_environment_type_id(environment_id, i64::from(remote_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(remote_allocation.kind, "tool");
    assert_eq!(remote_allocation.name, "remote-search");
    let remote_summary: DeploymentSummary = deps
        .full_deployment_repo
        .get_deployment_identity(environment_id, 4)
        .await
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(remote_summary.remote_tools.len(), 1);
    assert_eq!(
        remote_summary.remote_tools[0].name,
        ToolName::try_from("remote-search").unwrap()
    );
    assert!(remote_summary.published_tools.is_empty());
    assert_eq!(remote_summary.components.len(), 1);
    assert_eq!(
        remote_summary.components[0].revision,
        ComponentRevision::try_from(updated_component_revision_id).unwrap()
    );
    let staged = deps
        .full_deployment_repo
        .get_staged_identity(environment_id)
        .await
        .unwrap()
        .to_diffable()
        .unwrap();
    assert_eq!(staged.remote_tools.len(), 1);
    assert!(staged.published_tools.is_empty());

    let component_service = environment_service_deps(deps).component_service;
    let tool_release_service = match &deps.test_db {
        TestDb::Postgres(pool) => ToolReleaseService::new(
            Arc::new(DbToolReleaseRepo::new(pool.clone())),
            deps.account_service(),
            component_service.clone(),
            AccountId(owner_account_id),
        ),
        TestDb::Sqlite(pool) => ToolReleaseService::new(
            Arc::new(DbToolReleaseRepo::new(pool.clone())),
            deps.account_service(),
            component_service,
            AccountId(owner_account_id),
        ),
    };
    let original_zeta_id = published_zeta.release.tool_release_id;
    tool_release_service
        .de_publish(ToolReleaseId(original_zeta_id), &AuthCtx::System)
        .await
        .unwrap();
    assert!(matches!(
        tool_release_service
            .de_publish(ToolReleaseId(original_zeta_id), &AuthCtx::System)
            .await,
        Err(ToolReleaseError::ToolReleaseNotPublished)
    ));
    assert!(matches!(
        deps.full_deployment_repo
            .deploy_current(
                deployment_creation(
                    5,
                    updated_component_revision_id,
                    "5.0.0",
                    vec![make_test_tool("zeta", "1.0.0")],
                    Some("zeta"),
                    true,
                ),
                false,
            )
            .await,
        Err(DeployRepoError::ToolReleaseDePublishedConflict)
    ));
    assert_eq!(
        deps.tool_release_repo
            .get_by_id(original_zeta_id)
            .await
            .unwrap()
            .unwrap()
            .release
            .lifecycle,
        TOOL_RELEASE_LIFECYCLE_DE_PUBLISHED
    );
    let mut changed_while_de_published = make_test_tool("zeta", "1.0.0");
    changed_while_de_published.commands.nodes[0]
        .aliases
        .push("changed-while-de-published".to_string());
    assert!(matches!(
        deps.full_deployment_repo
            .deploy_current(
                deployment_creation(
                    5,
                    updated_component_revision_id,
                    "5.0.0",
                    vec![changed_while_de_published],
                    Some("zeta"),
                    false,
                ),
                false,
            )
            .await,
        Err(DeployRepoError::ToolReleaseDePublishedConflict)
    ));
    assert_eq!(
        deps.tool_release_repo
            .get_by_id(original_zeta_id)
            .await
            .unwrap()
            .unwrap()
            .release
            .lifecycle,
        TOOL_RELEASE_LIFECYCLE_DE_PUBLISHED
    );
    tool_release_service
        .restore(ToolReleaseId(original_zeta_id), &AuthCtx::System)
        .await
        .unwrap();
    assert!(matches!(
        tool_release_service
            .restore(ToolReleaseId(original_zeta_id), &AuthCtx::System)
            .await,
        Err(ToolReleaseError::ToolReleaseNotDePublished)
    ));

    let mut failed_publication = deployment_creation(
        5,
        updated_component_revision_id,
        "5.0.0",
        vec![make_test_tool("atomic-rollback", "1.0.0")],
        Some("atomic-rollback"),
        true,
    );
    failed_publication.registered_tools[0].owner_account_id = new_repo_uuid();
    assert!(
        deps.full_deployment_repo
            .deploy_current(failed_publication, false)
            .await
            .is_err()
    );
    assert!(
        deps.tool_release_repo
            .get_by_coordinates(owner_account_id, "atomic-rollback", "1.0.0")
            .await
            .unwrap()
            .is_none()
    );

    let mut changed_zeta = make_test_tool("zeta", "1.0.0");
    changed_zeta.commands.nodes[0]
        .aliases
        .push("changed-zeta".to_string());
    deps.environment_tool_grant_repo
        .create(EnvironmentToolGrantRecord::creation(
            EnvironmentId(environment_id),
            ToolReleaseId(original_zeta_id),
            false,
            false,
            true,
            AccountId(owner_account_id),
        ))
        .await
        .unwrap();
    let pinned_environment = deps.create_env(app.revision.application_id).await;
    let pinned_grant = EnvironmentToolGrantRecord::creation(
        EnvironmentId(pinned_environment.revision.environment_id),
        ToolReleaseId(original_zeta_id),
        false,
        true,
        false,
        AccountId(owner_account_id),
    );
    let pinned_grant_id = pinned_grant.environment_tool_grant_id;
    deps.environment_tool_grant_repo
        .create(pinned_grant)
        .await
        .unwrap();
    assert!(matches!(
        deps.full_deployment_repo
            .deploy_current(
                deployment_creation(
                    5,
                    updated_component_revision_id,
                    "5.0.0",
                    vec![changed_zeta.clone()],
                    Some("zeta"),
                    false,
                ),
                false,
            )
            .await,
        Err(DeployRepoError::ToolReleaseImmutableConflict)
    ));
    let env = deps
        .environment_repo
        .get_by_id(environment_id, false)
        .await
        .unwrap()
        .unwrap();
    let loose_publisher = deps
        .environment_repo
        .update({
            let mut revision = env.revision.clone();
            revision.revision_id += 1;
            revision.version_check = false;
            revision.audit = DeletableRevisionAuditFields::new(owner_account_id);
            revision
        })
        .await
        .unwrap();
    let consumer = deps.create_account().await;
    let consumer_app = deps.create_application(consumer.revision.account_id).await;
    let strict_consumer = deps.create_env(consumer_app.revision.application_id).await;
    let strict_following_grant = EnvironmentToolGrantRecord::creation(
        EnvironmentId(strict_consumer.revision.environment_id),
        ToolReleaseId(original_zeta_id),
        false,
        false,
        true,
        AccountId(consumer.revision.account_id),
    );
    deps.environment_tool_grant_repo
        .create(strict_following_grant.clone())
        .await
        .unwrap();
    let loose_publisher = loose_publisher
        .try_into_model(
            ApplicationName(app.revision.name.clone()),
            AccountId(owner_account_id),
            AccountEmail::new(owner_account_email.clone()),
        )
        .unwrap();

    let superseded_definition = make_test_tool("superseded-only", "1.0.0");
    let mut superseded_record = deps
        .tool_release_repo
        .get_by_id(original_zeta_id)
        .await
        .unwrap()
        .unwrap()
        .release;
    superseded_record.tool_release_id = new_repo_uuid();
    superseded_record.tool_name = "superseded-only".to_string();
    superseded_record.tool_definition = Blob::new(superseded_definition.clone());
    superseded_record.metadata_digest = golem_common::model::tool_release::tool_metadata_digest(
        TOOL_METADATA_WIT_VERSION,
        &superseded_definition,
    )
    .unwrap()
    .into();
    superseded_record.lifecycle = TOOL_RELEASE_LIFECYCLE_SUPERSEDED;
    deps.tool_release_repo
        .create(superseded_record)
        .await
        .unwrap();
    let superseded_plan = tool_release_service
        .plan_publications(
            &loose_publisher,
            vec![ToolPublication {
                name: ToolName::try_from("superseded-only").unwrap(),
                definition: superseded_definition,
            }],
            &AuthCtx::System,
        )
        .await
        .unwrap();
    assert_eq!(superseded_plan.len(), 1);
    assert_eq!(
        superseded_plan[0].action,
        ToolPublicationPlanAction::Publish
    );
    assert!(superseded_plan[0].reason.is_none());

    let publication_plan = tool_release_service
        .plan_publications(
            &loose_publisher,
            vec![ToolPublication {
                name: ToolName::try_from("zeta").unwrap(),
                definition: changed_zeta.clone(),
            }],
            &AuthCtx::System,
        )
        .await
        .unwrap();
    assert_eq!(publication_plan.len(), 1);
    assert_eq!(
        publication_plan[0].action,
        ToolPublicationPlanAction::Conflict
    );
    assert!(
        publication_plan[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("followed by a grant in a version-checked environment")
    );
    assert!(matches!(
        deps.full_deployment_repo
            .deploy_current(
                deployment_creation(
                    5,
                    updated_component_revision_id,
                    "5.0.0",
                    vec![changed_zeta.clone()],
                    Some("zeta"),
                    false,
                ),
                false,
            )
            .await,
        Err(DeployRepoError::ToolReleaseImmutableConflict)
    ));

    deps.environment_repo
        .delete({
            let mut revision = strict_consumer.revision.clone();
            revision.revision_id += 1;
            revision.audit = DeletableRevisionAuditFields::new(consumer.revision.account_id);
            revision
        })
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    let publication_plan = tool_release_service
        .plan_publications(
            &loose_publisher,
            vec![ToolPublication {
                name: ToolName::try_from("zeta").unwrap(),
                definition: changed_zeta.clone(),
            }],
            &AuthCtx::System,
        )
        .await
        .unwrap();
    assert_eq!(publication_plan.len(), 1);
    assert_eq!(
        publication_plan[0].action,
        ToolPublicationPlanAction::Publish,
        "grants belonging to deleted environments must not constrain live publications"
    );
    deps.full_deployment_repo
        .deploy_current(
            deployment_creation(
                5,
                updated_component_revision_id,
                "5.0.0",
                vec![changed_zeta],
                Some("zeta"),
                false,
            ),
            false,
        )
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    let replacement_zeta = deps
        .tool_release_repo
        .get_by_coordinates(owner_account_id, "zeta", "1.0.0")
        .await
        .unwrap()
        .unwrap();
    assert_ne!(replacement_zeta.release.tool_release_id, original_zeta_id);
    assert!(!replacement_zeta.release.immutable);
    assert_eq!(
        deps.tool_release_repo
            .get_by_id(original_zeta_id)
            .await
            .unwrap()
            .unwrap()
            .release
            .lifecycle,
        TOOL_RELEASE_LIFECYCLE_SUPERSEDED
    );
    assert!(matches!(
        deps.environment_tool_grant_repo
            .set_management(
                pinned_grant_id,
                pinned_environment.revision.environment_id,
                original_zeta_id,
                owner_account_id,
                true,
                true,
            )
            .await,
        Err(EnvironmentToolGrantRepoError::ConcurrentModification)
    ));
    let pinned_grant = deps
        .environment_tool_grant_repo
        .get_by_id(pinned_grant_id, false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pinned_grant.release.release.tool_release_id,
        original_zeta_id
    );
    assert!(pinned_grant.automatic);
    assert!(!pinned_grant.follow_coordinates);

    let stale_coordinate_grant = EnvironmentToolGrantRecord::creation(
        EnvironmentId(environment_id),
        ToolReleaseId(original_zeta_id),
        false,
        false,
        true,
        AccountId(owner_account_id),
    );
    assert!(
        deps.environment_tool_grant_repo
            .create(stale_coordinate_grant)
            .await
            .is_err()
    );

    let restore_result = tool_release_service
        .restore(ToolReleaseId(original_zeta_id), &AuthCtx::System)
        .await;
    assert!(matches!(
        restore_result,
        Err(ToolReleaseError::ToolReleaseNotDePublished)
    ));
    assert!(matches!(
        tool_release_service
            .de_publish(ToolReleaseId(original_zeta_id), &AuthCtx::System)
            .await,
        Err(ToolReleaseError::ToolReleaseNotPublished)
    ));

    deps.full_deployment_repo
        .deploy_current(
            deployment_creation(
                6,
                updated_component_revision_id,
                "6.0.0",
                Vec::new(),
                None,
                true,
            ),
            false,
        )
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    let empty_state: golem_common::model::tool::ToolDeploymentState = deps
        .full_deployment_repo
        .get_tool_deployment_state(environment_id, 6)
        .await
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(empty_state.deployment_revision.get(), 6);
    assert!(empty_state.registered_tools.is_empty());
    assert!(empty_state.tool_bindings.is_empty());

    deps.full_deployment_repo
        .set_current_deployment_current(owner_account_id, environment_id, 1)
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    let rolled_back: golem_common::model::tool::ToolDeploymentState = deps
        .full_deployment_repo
        .get_current_tool_deployment_state(environment_id)
        .await
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(rolled_back.deployment_revision.get(), 1);
    assert_eq!(
        rolled_back.registered_tools[&ToolName::try_from("alpha").unwrap()]
            .registration
            .definition
            .version,
        "1.0.0"
    );
    assert_eq!(rolled_back.registered_tools.len(), 2);

    match &deps.test_db {
        TestDb::Postgres(pool) => {
            pool.with_rw("test", "delete_universal_middleware_binding")
                .execute(
                sqlx::query("DELETE FROM deployment_tool_middleware_bindings WHERE environment_id = $1 AND deployment_revision_id = 6 AND scope = 'universal'")
                    .bind(environment_id),
            )
            .await
            .unwrap();
        }
        TestDb::Sqlite(pool) => {
            pool.with_rw("test", "delete_universal_middleware_binding")
                .execute(
                sqlx::query("DELETE FROM deployment_tool_middleware_bindings WHERE environment_id = $1 AND deployment_revision_id = 6 AND scope = 'universal'")
                    .bind(environment_id),
            )
            .await
            .unwrap();
        }
    };
    let missing_universal = deps
        .full_deployment_repo
        .get_tool_deployment_state(environment_id, 6)
        .await
        .err()
        .expect("missing universal binding must fail");
    assert!(
        missing_universal
            .to_string()
            .contains("exactly one universal binding")
    );

    match &deps.test_db {
        TestDb::Postgres(pool) => {
            pool.with_rw("test", "delete_middleware_snapshot")
                .execute(
                sqlx::query("DELETE FROM deployment_tool_middleware_snapshots WHERE environment_id = $1 AND deployment_revision_id = 6")
                    .bind(environment_id),
            )
            .await
            .unwrap();
        }
        TestDb::Sqlite(pool) => {
            pool.with_rw("test", "delete_middleware_snapshot")
                .execute(
                sqlx::query("DELETE FROM deployment_tool_middleware_snapshots WHERE environment_id = $1 AND deployment_revision_id = 6")
                    .bind(environment_id),
            )
            .await
            .unwrap();
        }
    };
    let missing_snapshot = deps
        .full_deployment_repo
        .get_tool_deployment_state(environment_id, 6)
        .await
        .err()
        .expect("missing middleware snapshot must fail");
    assert!(
        missing_snapshot
            .to_string()
            .contains("missing its middleware snapshot")
    );
}

struct ResolveTestEnv {
    owner_account_id: Uuid,
    app_name: String,
    env_name: String,
    environment_id: Uuid,
    deployment_revision_id: i64,
    agent_type_name: String,
}

async fn type_id_deployment(
    deps: &Deps,
    env: &ResolveTestEnv,
    revision: i64,
    name: &str,
) -> DeploymentRevisionCreationRecord {
    let source_agent = deps
        .full_deployment_repo
        .list_deployment_agent_types(env.environment_id, 1)
        .await
        .unwrap()
        .remove(0);
    let owner = deps
        .account_repo
        .get_by_id(env.owner_account_id)
        .await
        .unwrap()
        .unwrap();
    let agent = DeploymentRegisteredAgentTypeRecord::from_model(
        EnvironmentId(env.environment_id),
        DeploymentRevision::try_from(revision).unwrap(),
        PreparedAgentType {
            agent_type: make_test_agent_type(name),
            implemented_by: golem_common::model::agent::RegisteredAgentTypeImplementer {
                component_id: ComponentId(source_agent.component_id),
                component_revision: ComponentRevision::try_from(source_agent.component_revision_id)
                    .unwrap(),
                component_name: source_agent.component_name,
                account_id: AccountId(env.owner_account_id),
                account_email: AccountEmail::new(owner.revision.email),
            },
            webhook_prefix_authority_and_path: None,
        },
    );
    let tool = ToolRegistration {
        shell: false,
        name: ToolName::try_from(name).unwrap(),
        deployment_revision: DeploymentRevision::try_from(revision).unwrap(),
        release_id: None,
        definition: make_test_tool("implementation", "1.0.0"),
        configuration: ToolDeclarationConfig {
            tools: Default::default(),
            provision: ToolProvisionConfig::default(),
            binding: ToolBindingInput::default(),
            initial_permissions: Default::default(),
        },
        source: ToolSource::Component {
            component_id: ComponentId(agent.component_id),
            component_revision: ComponentRevision::try_from(agent.component_revision_id).unwrap(),
            component_name: golem_common::model::component::ComponentName(
                agent.component_name.clone(),
            ),
        },
        owner_account_id: AccountId(agent.owner_account_id),
        owner_account_email: golem_common::model::account::AccountEmail::new(
            agent.owner_account_email.clone(),
        ),
        metadata_version: TOOL_METADATA_WIT_VERSION.to_string(),
        metadata_digest: golem_common::model::tool_release::tool_metadata_digest(
            TOOL_METADATA_WIT_VERSION,
            &make_test_tool("implementation", "1.0.0"),
        )
        .unwrap(),
        initial_card: None,
    };
    let mut creation = empty_deployment_creation(
        env.environment_id,
        revision,
        &revision.to_string(),
        env.owner_account_id,
    );
    creation.registered_agent_types = vec![agent];
    creation.registered_tools = vec![DeploymentRegisteredToolRecord::from_model(
        EnvironmentId(env.environment_id),
        tool,
        false,
        None,
    )];
    creation
}

pub async fn test_tool_declaration_revisions(deps: &Deps) {
    let env = setup_resolve_env(deps).await;
    let mut initial_revisions = Vec::new();
    for deployment_revision in 2..=5 {
        let mut creation =
            type_id_deployment(deps, &env, deployment_revision, "first-declaration").await;
        creation.registered_agent_types.clear();
        let mut first = creation.registered_tools.remove(0);
        assert_eq!(first.tool_name, "first-declaration");
        assert_eq!(first.tool_definition.value().name(), Some("implementation"));
        let mut second = first.clone();
        second.tool_name = "second-declaration".into();
        let mut configuration = first.configuration.value().clone();
        let middleware_definition = ToolMiddleware {
            name: "declaration-middleware".into(),
            version: "1.0.0".into(),
            aliases: vec!["middleware-alias".into()],
            doc: Doc::default(),
            skip_on_cache_hit: false,
            parameter_schema: SchemaGraph::empty(),
            scope: ToolMiddlewareScope::Monomorphic(Box::new(
                golem_common::schema::tool::MonomorphicToolMiddlewareScope {
                    presented: make_test_tool("presentation", "1.0.0"),
                    expected: Some(first.tool_definition.value().clone()),
                },
            )),
        };
        let middleware_pin = RegisteredToolMiddleware {
            deployment_revision: DeploymentRevision::try_from(deployment_revision).unwrap(),
            release_id: None,
            metadata_digest: tool_middleware_metadata_digest(
                TOOL_METADATA_WIT_VERSION,
                &middleware_definition,
            )
            .unwrap(),
            definition: middleware_definition,
            provision: ToolProvisionConfig::default(),
            source: ToolMiddlewareSource::Component {
                component_id: ComponentId(first.component_id.unwrap()),
                component_revision: ComponentRevision::try_from(
                    first.component_revision_id.unwrap(),
                )
                .unwrap(),
                component_name: golem_common::model::component::ComponentName(
                    first.component_name.clone().unwrap(),
                ),
            },
            owner_account_id: AccountId(first.owner_account_id),
            owner_account_email: AccountEmail::new(first.owner_account_email.clone()),
            metadata_version: TOOL_METADATA_WIT_VERSION.into(),
        };
        configuration.binding.middleware = Some(vec![ToolMiddlewareInstallation {
            name: ToolMiddlewareName::try_from("middleware-alias").unwrap(),
            version: Some("1.0.0".into()),
            account: Some(AccountEmail::new(first.owner_account_email.clone())),
            parameters: NormalizedJsonValue::new(serde_json::json!({})),
            secret_keys_readable: None,
            secret_keys_revealable: None,
            filesystem_access: ToolFilesystemAccess::Unset,
        }]);
        let mut environment_middleware = middleware_pin.clone();
        environment_middleware.definition.name = "environment-middleware".into();
        environment_middleware.definition.aliases.clear();
        environment_middleware.definition.scope = ToolMiddlewareScope::Universal;
        environment_middleware.metadata_digest = tool_middleware_metadata_digest(
            TOOL_METADATA_WIT_VERSION,
            &environment_middleware.definition,
        )
        .unwrap();
        creation.registered_tool_middlewares = vec![middleware_pin.clone(), environment_middleware];
        if deployment_revision >= 3 {
            creation.universal_tool_middlewares = vec![ToolMiddlewareInstallation {
                name: ToolMiddlewareName::try_from("environment-middleware").unwrap(),
                version: None,
                account: None,
                parameters: NormalizedJsonValue::new(serde_json::json!({})),
                secret_keys_readable: None,
                secret_keys_revealable: None,
                filesystem_access: ToolFilesystemAccess::Unset,
            }];
        }
        configuration.binding.parameters = NormalizedJsonValue::new(serde_json::json!({
            "limit": if deployment_revision >= 4 { 20 } else { 10 }
        }));
        configuration.tools = BTreeSet::from([ToolName::try_from(if deployment_revision == 5 {
            "nested-audit"
        } else {
            "nested-search"
        })
        .unwrap()]);
        first.configuration = Blob::new(configuration);
        creation.registered_tools = vec![first, second];
        creation.environment_tool_middleware_bindings.insert(
            ToolName::try_from("first-declaration").unwrap(),
            ToolBindingInput {
                config_keys_readable: ConfigKeyScope::Keys(BTreeSet::from([
                    CanonicalAgentConfigPath(vec![format!("deployment-{deployment_revision}")]),
                ])),
                ..ToolBindingInput::default()
            },
        );
        let declarations = creation
            .registered_tools
            .iter()
            .map(|record| ToolRegistration {
                shell: false,
                name: ToolName::try_from(record.tool_name.as_str()).unwrap(),
                deployment_revision: DeploymentRevision::try_from(deployment_revision).unwrap(),
                release_id: record.tool_release_id.map(ToolReleaseId),
                definition: record.tool_definition.value().clone(),
                configuration: record.configuration.value().clone(),
                source: ToolSource::Component {
                    component_id: ComponentId(record.component_id.unwrap()),
                    component_revision: ComponentRevision::try_from(
                        record.component_revision_id.unwrap(),
                    )
                    .unwrap(),
                    component_name: golem_common::model::component::ComponentName(
                        record.component_name.clone().unwrap(),
                    ),
                },
                owner_account_id: AccountId(record.owner_account_id),
                owner_account_email: AccountEmail::new(record.owner_account_email.clone()),
                metadata_version: record.metadata_version.clone(),
                metadata_digest: record.metadata_digest.into(),
                initial_card: None,
            })
            .collect::<Vec<_>>();
        let compiled = compile_tool_middleware_chains(
            DeploymentRevision::try_from(deployment_revision).unwrap(),
            &declarations,
            &[],
            &creation.registered_tool_middlewares,
            &creation.universal_tool_middlewares,
            &creation.environment_tool_middleware_bindings,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            creation.tool_compatibility_mode,
        );
        assert!(compiled.errors.is_empty(), "{:?}", compiled.errors);
        assert_eq!(compiled.declaration_chains.len(), 2);
        let expected_chains = compiled.declaration_chains;
        assert_eq!(
            expected_chains[&ToolName::try_from("first-declaration").unwrap()]
                .effective_definition
                .name(),
            Some("presentation")
        );
        assert_eq!(
            expected_chains[&ToolName::try_from("first-declaration").unwrap()]
                .occurrences
                .len(),
            if deployment_revision >= 3 { 2 } else { 1 }
        );
        assert_eq!(
            expected_chains[&ToolName::try_from("second-declaration").unwrap()]
                .occurrences
                .len(),
            usize::from(deployment_revision >= 3)
        );
        creation.tool_declaration_middleware_chains = expected_chains.clone();
        deps.full_deployment_repo
            .deploy_current(creation, false)
            .await
            .unwrap()
            .signal_new_events_available(&deps.test_registry_change_notifier());
        let rows = deps
            .full_deployment_repo
            .list_deployment_registered_tools(env.environment_id, deployment_revision)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].tool_definition, rows[1].tool_definition);
        assert_eq!(rows[0].declaration_middlewares.value().len(), 1);
        assert_eq!(
            rows[0].declaration_middlewares.value()[0].source,
            middleware_pin.source
        );
        assert_eq!(
            rows[0].declaration_middlewares.value()[0].definition.name,
            "declaration-middleware"
        );
        assert!(rows[1].declaration_middlewares.value().is_empty());
        assert_ne!(rows[0].type_id, rows[1].type_id);
        let revisions = rows
            .iter()
            .map(|row| row.declaration_revision_id)
            .collect::<Vec<_>>();
        if deployment_revision == 2 {
            initial_revisions = revisions;
        } else if deployment_revision == 3 {
            assert_eq!(
                revisions, initial_revisions,
                "unrelated deployment changes must reuse declarations"
            );
        } else {
            assert_eq!(revisions[0], initial_revisions[0] + deployment_revision - 3);
            assert_eq!(revisions[1], initial_revisions[1]);
        }
        let state: golem_common::model::tool::ToolDeploymentState = deps
            .full_deployment_repo
            .get_tool_deployment_state(env.environment_id, deployment_revision)
            .await
            .unwrap()
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(
            state.registered_tools.len(),
            2,
            "declarations with no callers must persist"
        );
        assert!(state.tool_bindings.is_empty());
        assert_eq!(state.tool_declaration_middleware_chains, expected_chains);
        let distributed: golem_api_grpc::proto::golem::registry::ToolDeploymentState =
            state.clone().into();
        let received: golem_common::model::tool::ToolDeploymentState =
            distributed.try_into().unwrap();
        assert_eq!(received.registered_tools, state.registered_tools);
        assert_eq!(received.tool_declaration_middleware_chains, expected_chains);
        assert_eq!(
            state.tool_middleware_configuration.environment_bindings
                [&ToolName::try_from("first-declaration").unwrap()]
                .config_keys_readable,
            ConfigKeyScope::Keys(BTreeSet::from([CanonicalAgentConfigPath(vec![format!(
                "deployment-{deployment_revision}"
            )]),]))
        );
    }
    let old = deps
        .full_deployment_repo
        .get_tool_declaration_revision(
            env.environment_id,
            "first-declaration",
            initial_revisions[0],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        old.configuration.value().binding.parameters.0,
        serde_json::json!({"limit": 10})
    );
    assert_eq!(
        old.configuration.value().tools,
        BTreeSet::from([ToolName::try_from("nested-search").unwrap()])
    );
    deps.full_deployment_repo
        .set_current_deployment_current(env.owner_account_id, env.environment_id, 2)
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    let current = deps
        .full_deployment_repo
        .get_currently_deployed_revision(env.environment_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.revision_id, 2);
    let restored = deps
        .full_deployment_repo
        .list_deployment_registered_tools(env.environment_id, current.revision_id)
        .await
        .unwrap();
    assert_eq!(
        restored
            .iter()
            .map(|row| row.declaration_revision_id)
            .collect::<Vec<_>>(),
        initial_revisions
    );
    assert!(
        deps.full_deployment_repo
            .get_tool_declaration_revision(
                env.environment_id,
                "first-declaration",
                initial_revisions[0] + 1
            )
            .await
            .unwrap()
            .is_some()
    );

    let allocations = deps
        .full_deployment_repo
        .list_environment_type_ids(env.environment_id)
        .await
        .unwrap();
    let mut failed = type_id_deployment(deps, &env, 6, "failed-declaration").await;
    failed.registered_agent_types.clear();
    // The second insert fails after the first declaration and its mapping were inserted.
    let mut invalid = failed.registered_tools[0].clone();
    invalid.tool_name = "invalid-declaration".into();
    invalid.owner_account_id = new_repo_uuid();
    failed.registered_tools.push(invalid);
    assert!(
        deps.full_deployment_repo
            .deploy_current(failed, false)
            .await
            .is_err()
    );
    assert_eq!(
        deps.full_deployment_repo
            .list_environment_type_ids(env.environment_id)
            .await
            .unwrap(),
        allocations
    );
    assert!(
        deps.full_deployment_repo
            .list_deployment_registered_tools(env.environment_id, 6)
            .await
            .unwrap()
            .is_empty()
    );
    for name in ["failed-declaration", "invalid-declaration"] {
        assert!(
            deps.full_deployment_repo
                .get_tool_declaration_revision(env.environment_id, name, 0)
                .await
                .unwrap()
                .is_none()
        );
    }
    let revision_count: (i64,) = match &deps.test_db {
        TestDb::Postgres(pool) => pool
            .with_ro("test", "declaration_count")
            .fetch_one_as(
                sqlx::query_as(
                    "SELECT COUNT(*) FROM tool_declaration_revisions WHERE environment_id = $1",
                )
                .bind(env.environment_id),
            )
            .await
            .unwrap(),
        TestDb::Sqlite(pool) => pool
            .with_ro("test", "declaration_count")
            .fetch_one_as(
                sqlx::query_as(
                    "SELECT COUNT(*) FROM tool_declaration_revisions WHERE environment_id = $1",
                )
                .bind(env.environment_id),
            )
            .await
            .unwrap(),
    };
    assert_eq!(
        revision_count.0, 4,
        "failed transactions must not leave orphan revisions"
    );
}

pub async fn test_environment_type_ids_survive_removal_and_readdition(deps: &Deps) {
    use golem_common::model::type_id::TypeIdKind;
    let env = setup_resolve_env(deps).await;
    let initial = deps
        .full_deployment_repo
        .list_environment_type_ids(env.environment_id)
        .await
        .unwrap();
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].kind, "agent-type");
    assert_eq!(initial[0].type_id, 1);

    let creation = type_id_deployment(deps, &env, 2, "shared-name").await;
    let expected_agent = creation.registered_agent_types[0].clone();
    let expected_tool = creation.registered_tools[0].clone();
    deps.full_deployment_repo
        .deploy_current(creation, false)
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    let allocations = deps
        .full_deployment_repo
        .list_environment_type_ids(env.environment_id)
        .await
        .unwrap();
    assert_eq!(allocations.len(), 3);
    assert_eq!(
        allocations
            .iter()
            .map(|r| r.type_id)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([1, 2, 3])
    );
    let agent_id = allocations
        .iter()
        .find(|r| r.kind == "agent-type" && r.name == "shared-name")
        .unwrap()
        .type_id;
    let tool_id = allocations
        .iter()
        .find(|r| r.kind == "tool" && r.name == "shared-name")
        .unwrap()
        .type_id;
    assert_ne!(agent_id, tool_id);
    assert_eq!(
        deps.full_deployment_repo
            .get_environment_tool_type_id(env.environment_id, "shared-name")
            .await
            .unwrap()
            .unwrap()
            .type_id,
        tool_id
    );
    for (environment_id, name) in [
        (new_repo_uuid(), "shared-name"),
        (env.environment_id, "never-allocated"),
    ] {
        assert!(
            deps.full_deployment_repo
                .get_environment_tool_type_id(environment_id, name)
                .await
                .unwrap()
                .is_none()
        );
    }
    for row in &allocations {
        let reverse = deps
            .full_deployment_repo
            .get_environment_type_id(env.environment_id, row.type_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&reverse, row);
        let (kind, name, id) = reverse.into_model().unwrap();
        assert_eq!(
            kind,
            if row.kind == "tool" {
                TypeIdKind::Tool
            } else {
                TypeIdKind::AgentType
            }
        );
        assert_eq!(name, row.name);
        assert_eq!(i64::from(id), row.type_id);
    }
    assert!(
        deps.full_deployment_repo
            .get_environment_type_id(env.environment_id, 999)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        deps.full_deployment_repo
            .get_environment_type_id(new_repo_uuid(), agent_id)
            .await
            .unwrap()
            .is_none()
    );

    for revision in [2, 4] {
        if revision == 4 {
            deps.full_deployment_repo
                .deploy_current(
                    type_id_deployment(deps, &env, revision, "shared-name").await,
                    false,
                )
                .await
                .unwrap()
                .signal_new_events_available(&deps.test_registry_change_notifier());
        }
        let agent = deps
            .full_deployment_repo
            .list_deployment_agent_types(env.environment_id, revision)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(agent.type_id, agent_id);
        assert_eq!(agent.environment_id, expected_agent.environment_id);
        assert_eq!(agent.deployment_revision_id, revision);
        assert_eq!(agent.agent_type_name, expected_agent.agent_type_name);
        assert_eq!(
            agent.canonical_agent_type_name,
            expected_agent.canonical_agent_type_name
        );
        assert_eq!(agent.component_id, expected_agent.component_id);
        assert_eq!(
            agent.component_revision_id,
            expected_agent.component_revision_id
        );
        assert_eq!(agent.component_name, expected_agent.component_name);
        assert_eq!(
            agent.webhook_prefix_authority_and_path,
            expected_agent.webhook_prefix_authority_and_path
        );
        assert_eq!(agent.agent_type, expected_agent.agent_type);
        let mut tool = deps
            .full_deployment_repo
            .get_deployment_registered_tool(env.environment_id, revision, "shared-name")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tool.type_id, Some(tool_id));
        let allocated: RegisteredTool = tool.clone().try_into().unwrap();
        assert_eq!(i64::from(allocated.type_id), tool_id);
        tool.type_id = None;
        tool.deployment_revision_id = 2;
        assert_eq!(tool, expected_tool);
        let resolved = deps
            .full_deployment_repo
            .resolve_agent_type_by_names(
                env.owner_account_id,
                &env.app_name,
                &env.env_name,
                "shared-name",
                None,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.type_id, agent_id);
        if revision == 2 {
            deps.full_deployment_repo
                .deploy_current(
                    empty_deployment_creation(
                        env.environment_id,
                        3,
                        "removed",
                        env.owner_account_id,
                    ),
                    false,
                )
                .await
                .unwrap()
                .signal_new_events_available(&deps.test_registry_change_notifier());
            assert!(
                deps.full_deployment_repo
                    .list_deployment_agent_types(env.environment_id, 3)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(
                deps.full_deployment_repo
                    .list_deployment_registered_tools(env.environment_id, 3)
                    .await
                    .unwrap()
                    .is_empty()
            );
            let retained = deps
                .full_deployment_repo
                .list_retained_agent_types(env.environment_id, "shared-name")
                .await
                .unwrap();
            assert_eq!(retained.len(), 1);
            assert_eq!(retained[0].type_id, Some(agent_id));
            assert_eq!(retained[0].component_id, expected_agent.component_id);
            assert_eq!(retained[0].deployment_revision_id, 2);
            assert_eq!(
                deps.full_deployment_repo
                    .get_environment_tool_type_id(env.environment_id, "shared-name")
                    .await
                    .unwrap()
                    .unwrap()
                    .type_id,
                tool_id
            );
        }
        let retained = deps
            .full_deployment_repo
            .list_environment_type_ids(env.environment_id)
            .await
            .unwrap();
        assert_eq!(retained.len(), allocations.len());
        for row in &allocations {
            assert!(retained.contains(row));
        }
    }

    let component = deps
        .component_repo
        .create(
            env.environment_id,
            "new-implementer",
            ComponentRevisionRecord {
                component_id: new_repo_uuid(),
                revision_id: 0,
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(env.owner_account_id),
                size: 0.into(),
                metadata: Blob::new(ComponentMetadata::from_parts(
                    KnownExports::default(),
                    vec![],
                    vec![],
                    BTreeMap::new(),
                )),
                object_store_key: "".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            Vec::new(),
        )
        .await
        .unwrap();
    let mut moved = type_id_deployment(deps, &env, 5, "shared-name").await;
    moved.registered_agent_types[0].component_id = component.revision.component_id;
    moved.registered_agent_types[0].component_revision_id = component.revision.revision_id;
    deps.full_deployment_repo
        .deploy_current(moved, false)
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    let retained = deps
        .full_deployment_repo
        .list_retained_agent_types(env.environment_id, "shared-name")
        .await
        .unwrap();
    assert_eq!(retained.len(), 2);
    assert_eq!(retained[0].component_id, component.revision.component_id);
    assert_eq!(retained[0].deployment_revision_id, 5);
    assert_eq!(retained[1].component_id, expected_agent.component_id);
    assert_eq!(retained[1].deployment_revision_id, 4);
    assert!(
        retained
            .iter()
            .all(|declaration| declaration.type_id == Some(agent_id))
    );
    deps.full_deployment_repo
        .deploy_current(
            type_id_deployment(deps, &env, 6, "renamed-tool").await,
            false,
        )
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    let old = deps
        .full_deployment_repo
        .get_environment_tool_type_id(env.environment_id, "shared-name")
        .await
        .unwrap()
        .unwrap();
    let renamed = deps
        .full_deployment_repo
        .get_environment_tool_type_id(env.environment_id, "renamed-tool")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old.type_id, tool_id);
    assert_ne!(old.type_id, renamed.type_id);
}

pub async fn test_environment_type_ids_rollback_and_environment_isolation(deps: &Deps) {
    let first = setup_resolve_env(deps).await;
    let second = setup_resolve_env(deps).await;
    let before = deps
        .full_deployment_repo
        .list_environment_type_ids(first.environment_id)
        .await
        .unwrap();
    let epoch = deps
        .full_deployment_repo
        .get_http_routing_epoch(first.environment_id)
        .await
        .unwrap();
    let mut failed = type_id_deployment(deps, &first, 2, "rolled-back").await;
    // The component FK is checked after the new names have been allocated.
    failed.registered_agent_types[0].component_id = new_repo_uuid();
    assert!(
        deps.full_deployment_repo
            .deploy(failed, false, epoch)
            .await
            .is_err()
    );
    assert_eq!(
        deps.full_deployment_repo
            .list_environment_type_ids(first.environment_id)
            .await
            .unwrap(),
        before
    );
    assert_eq!(
        deps.full_deployment_repo
            .get_http_routing_epoch(first.environment_id)
            .await
            .unwrap(),
        epoch
    );
    assert!(
        deps.full_deployment_repo
            .list_deployment_agent_types(first.environment_id, 2)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        deps.full_deployment_repo
            .list_deployment_registered_tools(first.environment_id, 2)
            .await
            .unwrap()
            .is_empty()
    );

    for env in [&first, &second] {
        deps.full_deployment_repo
            .deploy_current(type_id_deployment(deps, env, 2, "same-name").await, false)
            .await
            .unwrap()
            .signal_new_events_available(&deps.test_registry_change_notifier());
    }
    let first_rows = deps
        .full_deployment_repo
        .list_environment_type_ids(first.environment_id)
        .await
        .unwrap();
    let second_rows = deps
        .full_deployment_repo
        .list_environment_type_ids(second.environment_id)
        .await
        .unwrap();
    assert_eq!(first_rows.len(), 3);
    assert_eq!(second_rows.len(), 3);
    for row in first_rows.iter().filter(|r| r.name == "same-name") {
        assert!(second_rows.contains(row));
    }
    deps.full_deployment_repo
        .deploy_current(
            type_id_deployment(deps, &first, 3, "first-only").await,
            false,
        )
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    let expanded = deps
        .full_deployment_repo
        .list_environment_type_ids(first.environment_id)
        .await
        .unwrap();
    assert_eq!(expanded.len(), 5);
    assert_eq!(
        expanded
            .iter()
            .filter(|r| r.name == "first-only")
            .map(|r| r.type_id)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([4, 5])
    );
    assert_eq!(
        deps.full_deployment_repo
            .list_environment_type_ids(second.environment_id)
            .await
            .unwrap(),
        second_rows
    );
    for id in [4, 5] {
        assert!(
            deps.full_deployment_repo
                .get_environment_type_id(second.environment_id, id)
                .await
                .unwrap()
                .is_none()
        );
    }
}

pub async fn test_environment_discovered_tool_type_ids(deps: &Deps) {
    let env = setup_resolve_env(deps).await;
    use golem_common::model::environment::EnvironmentIdentity;
    use golem_mcp_import::tool::{Limits, ProjectedTool};
    use golem_schema::schema::render::json_value::from_untrusted_json_value;
    use golem_service_base::model::auth::tool_invocation::{
        ImportedToolInvocation, ToolTypeIdAllocation, tool_invocation,
    };
    let registered = deps
        .full_deployment_repo
        .list_deployment_agent_types(env.environment_id, 1)
        .await
        .unwrap()
        .remove(0);
    let component: golem_service_base::model::component::Component = deps
        .component_repo
        .get_by_id_and_revision(registered.component_id, registered.component_revision_id)
        .await
        .unwrap()
        .unwrap()
        .record
        .try_into_model()
        .unwrap();
    let identity = EnvironmentIdentity::from(&component);
    let definition = ProjectedTool::new(
        &serde_json::json!({
            "name": "discovered-a",
            "inputSchema": {
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        "discovered-a",
        Limits::default(),
    )
    .unwrap()
    .definition;
    let graph = definition.canonical_input_record_schema(0).unwrap();
    let value = from_untrusted_json_value(
        &graph,
        &graph.root,
        &serde_json::json!({"path": "/workspace/discovered"}),
    )
    .unwrap();
    let input = TypedSchemaValue::new(graph, value);
    let actual = tool_invocation(&definition, &[], &input).unwrap();
    let invocation = |name: &str| ImportedToolInvocation {
        environment_id: EnvironmentId(env.environment_id),
        tool_name: ToolName::try_from(name).unwrap(),
        command_path: Vec::new(),
        unique: golem_common::model::InvocationId(Uuid::new_v4()),
        input: input.clone(),
    };
    let epoch = deps
        .full_deployment_repo
        .get_http_routing_epoch(env.environment_id)
        .await
        .unwrap();
    let creation = type_id_deployment(deps, &env, 2, "shared-name").await;
    let shared_request = invocation("shared-name");
    let first_request = invocation("discovered-a");
    let second_request = invocation("discovered-b");
    let (first, second, deployed) = tokio::join!(
        deps.full_deployment_repo.allocate_imported_tool_type_id(
            &first_request,
            &identity,
            &actual,
            &AuthCtx::System,
            epoch,
        ),
        deps.full_deployment_repo.allocate_imported_tool_type_id(
            &second_request,
            &identity,
            &actual,
            &AuthCtx::System,
            epoch,
        ),
        deps.full_deployment_repo.deploy(creation, false, epoch),
    );
    deployed
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    for (request, result) in [(&first_request, first), (&second_request, second)] {
        match result {
            Ok(ToolTypeIdAllocation::Allowed(_)) | Err(DeployRepoError::ConcurrentModification) => {
            }
            other => panic!("unexpected allocation outcome: {other:?}"),
        }
        deps.full_deployment_repo
            .allocate_imported_tool_type_id(
                request,
                &identity,
                &actual,
                &AuthCtx::System,
                epoch + 1,
            )
            .await
            .unwrap();
    }
    let rows = deps
        .full_deployment_repo
        .list_environment_type_ids(env.environment_id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 5);
    assert_eq!(
        rows.iter().map(|row| row.type_id).collect::<BTreeSet<_>>(),
        BTreeSet::from([1, 2, 3, 4, 5])
    );
    let shared = rows
        .iter()
        .find(|row| row.kind == "tool" && row.name == "shared-name")
        .unwrap();
    let agent = rows
        .iter()
        .find(|row| row.kind == "agent-type" && row.name == "shared-name")
        .unwrap();
    assert_ne!(shared.type_id, agent.type_id);
    let registered = deps
        .full_deployment_repo
        .list_deployment_registered_tools(env.environment_id, 2)
        .await
        .unwrap();
    assert_eq!(registered.len(), 1);
    assert_eq!(
        registered[0].type_id,
        Some(shared.type_id),
        "static and discovered names share the retained Tool identity"
    );
    assert!(matches!(
        deps.full_deployment_repo
            .allocate_imported_tool_type_id(
                &invocation("stale-snapshot"),
                &identity,
                &actual,
                &AuthCtx::System,
                epoch,
            )
            .await,
        Err(DeployRepoError::ConcurrentModification),
    ));
    assert!(
        deps.full_deployment_repo
            .get_environment_tool_type_id(env.environment_id, "never-discovered")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        deps.full_deployment_repo
            .list_environment_type_ids(env.environment_id)
            .await
            .unwrap(),
        rows
    );
    assert_eq!(
        deps.full_deployment_repo
            .get_http_routing_epoch(env.environment_id)
            .await
            .unwrap(),
        epoch + 1,
        "admission shares deployment's row lock but does not mutate the routing epoch"
    );
    for request in [&shared_request, &first_request] {
        deps.full_deployment_repo
            .allocate_imported_tool_type_id(
                request,
                &identity,
                &actual,
                &AuthCtx::System,
                epoch + 1,
            )
            .await
            .unwrap();
    }
    assert_eq!(
        deps.full_deployment_repo
            .list_environment_type_ids(env.environment_id)
            .await
            .unwrap(),
        rows
    );
    deps.full_deployment_repo
        .deploy_current(
            type_id_deployment(deps, &env, 3, "replacement").await,
            false,
        )
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    deps.full_deployment_repo
        .allocate_imported_tool_type_id(
            &shared_request,
            &identity,
            &actual,
            &AuthCtx::System,
            epoch + 2,
        )
        .await
        .unwrap();
    assert_eq!(
        deps.full_deployment_repo
            .get_environment_tool_type_id(env.environment_id, "shared-name")
            .await
            .unwrap()
            .unwrap(),
        *shared
    );
}

pub async fn test_environment_type_ids_concurrent_deployments(deps: &Deps) {
    let env = setup_resolve_env(deps).await;
    let first = type_id_deployment(deps, &env, 2, "first-contender").await;
    let second = type_id_deployment(deps, &env, 2, "second-contender").await;
    let epoch = deps
        .full_deployment_repo
        .get_http_routing_epoch(env.environment_id)
        .await
        .unwrap();
    let (first, second) = tokio::join!(
        deps.full_deployment_repo.deploy(first, false, epoch),
        deps.full_deployment_repo.deploy(second, false, epoch),
    );
    let winner = match (first, second) {
        (Ok(result), Err(DeployRepoError::ConcurrentModification)) => {
            result.signal_new_events_available(&deps.test_registry_change_notifier());
            "first-contender"
        }
        (Err(DeployRepoError::ConcurrentModification), Ok(result)) => {
            result.signal_new_events_available(&deps.test_registry_change_notifier());
            "second-contender"
        }
        _ => panic!(
            "expected one committed deployment and one ConcurrentModification, not a SQL uniqueness error"
        ),
    };
    let rows = deps
        .full_deployment_repo
        .list_environment_type_ids(env.environment_id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows.iter().map(|r| r.type_id).collect::<BTreeSet<_>>(),
        BTreeSet::from([1, 2, 3])
    );
    assert_eq!(rows.iter().filter(|r| r.name == winner).count(), 2);
    let agents = deps
        .full_deployment_repo
        .list_deployment_agent_types(env.environment_id, 2)
        .await
        .unwrap();
    let tools = deps
        .full_deployment_repo
        .list_deployment_registered_tools(env.environment_id, 2)
        .await
        .unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(tools.len(), 1);
    assert_eq!(agents[0].agent_type_name, winner);
    assert_eq!(tools[0].tool_name, winner);
    assert_eq!(
        agents[0].type_id,
        rows.iter()
            .find(|r| r.name == winner && r.kind == "agent-type")
            .unwrap()
            .type_id
    );
    assert_eq!(
        tools[0].type_id,
        Some(
            rows.iter()
                .find(|r| r.name == winner && r.kind == "tool")
                .unwrap()
                .type_id
        )
    );
}

/// Sets up: owner account → application → environment → deployment with one agent type.
/// Returns the environment context for use in resolve_agent_type_by_names tests.
async fn setup_resolve_env(deps: &Deps) -> ResolveTestEnv {
    let email = format!("resolve-test-{}@golem.test", new_repo_uuid());
    let owner = deps.create_account_with_email(&email).await;
    let owner_account_id = owner.revision.account_id;
    let app_name = format!("resolve-app-{}", new_repo_uuid());
    let env_name = format!("resolve-env-{}", new_repo_uuid());

    let app = deps
        .application_repo
        .create(
            owner_account_id,
            ApplicationRevisionRecord {
                application_id: new_repo_uuid(),
                revision_id: 0,
                name: app_name.clone(),
                audit: DeletableRevisionAuditFields::new(owner_account_id),
            },
        )
        .await
        .unwrap();

    let env_revision = EnvironmentRevisionRecord {
        environment_id: new_repo_uuid(),
        revision_id: 0,
        name: env_name.clone(),
        audit: DeletableRevisionAuditFields::new(owner_account_id),
        compatibility_check: false,
        tool_compatibility_mode: "structural-subtype".to_string(),
        version_check: false,
        security_overrides: false,
        hash: SqlBlake3Hash::empty(),
    };
    let env = deps
        .environment_repo
        .create(
            app.revision.application_id,
            env_revision.clone(),
            test_environment_default_card_record(env_revision.environment_id),
        )
        .await
        .unwrap();

    let environment_id = env.revision.environment_id;

    // Create a component (required by FK on deployment_registered_agent_types)
    let component_name = format!("test-component-{}", new_repo_uuid());
    let component = deps
        .component_repo
        .create(
            environment_id,
            &component_name,
            ComponentRevisionRecord {
                component_id: new_repo_uuid(),
                revision_id: 0,
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner_account_id),
                size: 0.into(),
                metadata: Blob::new(ComponentMetadata::from_parts(
                    KnownExports::default(),
                    vec![],
                    vec![],
                    BTreeMap::new(),
                )),
                object_store_key: "".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            Vec::new(),
        )
        .await
        .unwrap();

    let component_id = component.revision.component_id;
    let component_revision_id = component.revision.revision_id;

    let agent_type_name = format!("TestAgent{}", new_repo_uuid().simple());
    let agent_type = make_test_agent_type(&agent_type_name);
    let deployment_revision_id: i64 = 1;

    let agent_type_record = DeploymentRegisteredAgentTypeRecord {
        type_id: None,
        environment_id,
        deployment_revision_id,
        agent_type_name: agent_type_name.clone(),
        component_id,
        component_revision_id,
        component_name,
        owner_account_id,
        owner_account_email: email.clone(),
        webhook_prefix_authority_and_path: None,
        agent_type: Blob::new(agent_type),
        canonical_agent_type_name: agent_type_name.to_kebab_case(),
    };

    let deployment_creation = DeploymentRevisionCreationRecord {
        environment_id,
        deployment_revision_id,
        version: "1.0.0".to_string(),
        hash: SqlBlake3Hash::empty(),
        components: vec![],
        http_api_deployments: vec![],
        mcp_deployments: vec![],
        compiled_routes: vec![],
        compiled_mcp: vec![],
        registered_agent_types: vec![agent_type_record],
        tool_releases: vec![],
        registered_tools: vec![],
        agent_tool_bindings: vec![],
        mcp_imports: vec![],
        registered_tool_middlewares: Vec::new(),
        tool_declaration_middleware_chains: BTreeMap::new(),
        tool_middleware_releases: Vec::new(),
        universal_tool_middlewares: Vec::new(),
        tool_compatibility_mode: Default::default(),
        published_tool_middlewares: Vec::new(),
        remote_tool_middlewares: Vec::new(),
        environment_tool_middleware_bindings: Default::default(),
        agent_tool_middleware_bindings: Default::default(),
        created_agent_secrets: vec![],
        updated_agent_secrets: vec![],
        replaced_agent_secrets: vec![],
        created_resource_definitions: vec![],
        created_retry_policies: vec![],
        user_account_id: owner_account_id,
        new_tool_initial_cards: Default::default(),
    };

    deps.full_deployment_repo
        .deploy_current(deployment_creation, false)
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());

    ResolveTestEnv {
        owner_account_id,
        app_name,
        env_name,
        environment_id,
        deployment_revision_id,
        agent_type_name,
    }
}

/// Caller owns env → works (no email)
pub async fn test_resolve_agent_type_owner_no_email(deps: &Deps) {
    let env = setup_resolve_env(deps).await;

    let result = deps
        .full_deployment_repo
        .resolve_agent_type_by_names(
            env.owner_account_id,
            &env.app_name,
            &env.env_name,
            &env.agent_type_name,
            None, // latest deployment
            None, // no owner email → use caller's own account
        )
        .await
        .unwrap();

    let_assert!(Some(record) = result);
    check!(record.agent_type_name == env.agent_type_name);
    check!(record.environment_id == env.environment_id);
    check!(record.deployment_revision_id == env.deployment_revision_id);
    check!(record.owner_account_id == env.owner_account_id);
}

/// Env exists but no current deployment (latest) → None
pub async fn test_resolve_agent_type_no_deployment_returns_none(deps: &Deps) {
    let email = format!("no-deploy-{}@golem.test", new_repo_uuid());
    let owner = deps.create_account_with_email(&email).await;
    let owner_account_id = owner.revision.account_id;
    let app_name = format!("no-deploy-app-{}", new_repo_uuid());
    let env_name = format!("no-deploy-env-{}", new_repo_uuid());

    let app = deps
        .application_repo
        .create(
            owner_account_id,
            ApplicationRevisionRecord {
                application_id: new_repo_uuid(),
                revision_id: 0,
                name: app_name.clone(),
                audit: DeletableRevisionAuditFields::new(owner_account_id),
            },
        )
        .await
        .unwrap();

    let env_revision = EnvironmentRevisionRecord {
        environment_id: new_repo_uuid(),
        revision_id: 0,
        name: env_name.clone(),
        audit: DeletableRevisionAuditFields::new(owner_account_id),
        compatibility_check: false,
        tool_compatibility_mode: "structural-subtype".to_string(),
        version_check: false,
        security_overrides: false,
        hash: SqlBlake3Hash::empty(),
    };
    deps.environment_repo
        .create(
            app.revision.application_id,
            env_revision.clone(),
            test_environment_default_card_record(env_revision.environment_id),
        )
        .await
        .unwrap();

    // No deployment created — resolve latest should return None
    let result = deps
        .full_deployment_repo
        .resolve_agent_type_by_names(
            owner_account_id,
            &app_name,
            &env_name,
            "SomeAgent",
            None, // latest
            None,
        )
        .await
        .unwrap();

    assert!(result.is_none());
}

/// Specific deployment revision not present → None
pub async fn test_resolve_agent_type_nonexistent_revision_returns_none(deps: &Deps) {
    let env = setup_resolve_env(deps).await;

    let result = deps
        .full_deployment_repo
        .resolve_agent_type_by_names(
            env.owner_account_id,
            &env.app_name,
            &env.env_name,
            &env.agent_type_name,
            Some(9999), // non-existent revision
            None,
        )
        .await
        .unwrap();

    assert!(result.is_none());
}

/// Email doesn't exist → None (no existence leak)
pub async fn test_resolve_agent_type_unknown_email_returns_none(deps: &Deps) {
    let env = setup_resolve_env(deps).await;

    let grantee = deps.create_account().await;

    let result = deps
        .full_deployment_repo
        .resolve_agent_type_by_names(
            grantee.revision.account_id,
            &env.app_name,
            &env.env_name,
            &env.agent_type_name,
            None,
            Some("nonexistent-user@nowhere.example"),
        )
        .await
        .unwrap();

    assert!(result.is_none());
}

pub async fn test_mcp_deployment_create_and_update(deps: &Deps) {
    let user = deps.create_account().await;
    let app = deps.create_application(user.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;

    let deployment_id = new_repo_uuid();
    let domain = "test-mcp.com";
    let revision_0 = McpDeploymentRevisionRecord {
        mcp_deployment_id: deployment_id,
        revision_id: 0,
        hash: SqlBlake3Hash::empty(),
        data: Blob::new(McpDeploymentData {
            agents: Default::default(),
            tools: Default::default(),
        }),
        audit: DeletableRevisionAuditFields::new(user.revision.account_id),
    };

    let _created_deployment = deps
        .mcp_deployment_repo
        .create(env.revision.environment_id, domain, revision_0.clone())
        .await
        .unwrap();

    let fetched_deployment = deps
        .mcp_deployment_repo
        .get_staged_by_id(deployment_id)
        .await
        .unwrap();
    let_assert!(Some(fetched_deployment) = fetched_deployment);
    assert!(fetched_deployment.deployment.revision.revision_id == revision_0.revision_id);
    assert!(fetched_deployment.deployment.domain == domain);

    let fetched_by_domain = deps
        .mcp_deployment_repo
        .get_staged_by_domain(env.revision.environment_id, domain)
        .await
        .unwrap();
    let_assert!(Some(fetched_by_domain) = fetched_by_domain);
    assert!(fetched_by_domain.revision.revision_id == revision_0.revision_id);
    assert!(fetched_by_domain.domain == domain);

    // Update the deployment (domain stays the same, only data changes)
    let revision_1 = McpDeploymentRevisionRecord {
        mcp_deployment_id: deployment_id,
        revision_id: 1,
        hash: SqlBlake3Hash::empty(),
        data: Blob::new(McpDeploymentData {
            agents: Default::default(),
            tools: Default::default(),
        }),
        audit: DeletableRevisionAuditFields::new(user.revision.account_id),
    };

    let updated_deployment = deps
        .mcp_deployment_repo
        .update(revision_1.clone())
        .await
        .unwrap();

    assert!(updated_deployment.revision.revision_id == revision_1.revision_id);
    assert!(updated_deployment.domain == domain);

    // Domain should still be found
    let domain_query = deps
        .mcp_deployment_repo
        .get_staged_by_domain(env.revision.environment_id, domain)
        .await
        .unwrap();
    let_assert!(Some(domain_query) = domain_query);
    assert!(domain_query.revision.revision_id == revision_1.revision_id);
    assert!(domain_query.domain == domain);
}

pub async fn test_mcp_deployment_list_and_delete(deps: &Deps) {
    let user = deps.create_account().await;
    let app = deps.create_application(user.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;

    let deployment_id = new_repo_uuid();
    let domain = "test-mcp-1.com";
    let revision_0 = McpDeploymentRevisionRecord {
        mcp_deployment_id: deployment_id,
        revision_id: 0,
        hash: SqlBlake3Hash::empty(),
        data: Blob::new(McpDeploymentData {
            agents: Default::default(),
            tools: Default::default(),
        }),
        audit: DeletableRevisionAuditFields::new(user.revision.account_id),
    };

    let _created_deployment = deps
        .mcp_deployment_repo
        .create(env.revision.environment_id, domain, revision_0.clone())
        .await
        .unwrap();

    let deployments = deps
        .mcp_deployment_repo
        .list_staged(env.revision.environment_id)
        .await
        .unwrap();

    assert!(deployments.len() == 1);

    // Update the deployment
    let revision_1 = McpDeploymentRevisionRecord {
        mcp_deployment_id: deployment_id,
        revision_id: 1,
        hash: SqlBlake3Hash::empty(),
        data: Blob::new(McpDeploymentData {
            agents: Default::default(),
            tools: Default::default(),
        }),
        audit: DeletableRevisionAuditFields::new(user.revision.account_id),
    };

    let _updated_deployment = deps
        .mcp_deployment_repo
        .update(revision_1.clone())
        .await
        .unwrap();

    let deployments = deps
        .mcp_deployment_repo
        .list_staged(env.revision.environment_id)
        .await
        .unwrap();

    assert!(deployments.len() == 1);

    // Create another deployment
    let other_deployment_id = new_repo_uuid();
    let other_domain = "test-mcp-2.com";
    let other_revision_0 = McpDeploymentRevisionRecord {
        mcp_deployment_id: other_deployment_id,
        revision_id: 0,
        hash: SqlBlake3Hash::empty(),
        data: Blob::new(McpDeploymentData {
            agents: Default::default(),
            tools: Default::default(),
        }),
        audit: DeletableRevisionAuditFields::new(user.revision.account_id),
    };

    let _created_other_deployment = deps
        .mcp_deployment_repo
        .create(
            env.revision.environment_id,
            other_domain,
            other_revision_0.clone(),
        )
        .await
        .unwrap();

    let deployments = deps
        .mcp_deployment_repo
        .list_staged(env.revision.environment_id)
        .await
        .unwrap();

    assert!(deployments.len() == 2);

    let delete_with_old_revision = deps
        .mcp_deployment_repo
        .delete(user.revision.account_id, deployment_id, 1)
        .await;

    let_assert!(Err(McpDeploymentRepoError::ConcurrentModification) = delete_with_old_revision);

    deps.mcp_deployment_repo
        .delete(user.revision.account_id, deployment_id, 2)
        .await
        .unwrap();

    let deployments = deps
        .mcp_deployment_repo
        .list_staged(env.revision.environment_id)
        .await
        .unwrap();

    assert!(deployments.len() == 1);
}

pub async fn test_registry_change_record_and_query(deps: &Deps) {
    let env_id1 = new_repo_uuid();
    let env_id2 = new_repo_uuid();

    // Capture baseline cursor (other tests may have inserted events)
    let baseline = deps
        .registry_change_repo
        .get_latest_event_id()
        .await
        .unwrap()
        .unwrap_or(ChangeEventId(0));

    // Record first event
    let id1 = deps
        .record_registry_change_event(NewRegistryChangeEvent::deployment_changed(env_id1, 1, 1))
        .await;
    assert!(id1 > baseline);

    // Record second event
    let id2 = deps
        .record_registry_change_event(NewRegistryChangeEvent::deployment_changed(env_id2, 2, 2))
        .await;
    assert!(id2 > id1);

    // Record third event for same environment
    let id3 = deps
        .record_registry_change_event(NewRegistryChangeEvent::deployment_changed(env_id1, 3, 3))
        .await;
    assert!(id3 > id2);

    // get_latest_event_id returns latest
    let latest = deps
        .registry_change_repo
        .get_latest_event_id()
        .await
        .unwrap();
    assert!(latest == Some(id3));

    // get_events_since with baseline cursor returns our 3 events
    let events = deps
        .registry_change_repo
        .get_events_since(baseline, u32::MAX)
        .await
        .unwrap();
    assert!(events.len() >= 3);
    // Find our events by id
    let our_events: Vec<_> = events.iter().filter(|e| e.event_id() >= id1).collect();
    assert!(our_events.len() == 3);
    assert!(our_events[0].event_id() == id1);
    assert!(matches!(
        &our_events[0],
        RegistryChangeEvent::DeploymentChanged { environment_id, deployment_revision_id: 1, .. }
        if *environment_id == env_id1
    ));
    assert!(our_events[1].event_id() == id2);
    assert!(matches!(
        &our_events[1],
        RegistryChangeEvent::DeploymentChanged { environment_id, deployment_revision_id: 2, .. }
        if *environment_id == env_id2
    ));
    assert!(our_events[2].event_id() == id3);

    // get_events_since returns at most the limit, oldest first
    let events = deps
        .registry_change_repo
        .get_events_since(id1, 1)
        .await
        .unwrap();
    assert!(events.len() == 1);
    assert!(events[0].event_id() == id2);

    // get_events_since with cursor at id2 returns only id3
    let events = deps
        .registry_change_repo
        .get_events_since(id2, u32::MAX)
        .await
        .unwrap();
    assert!(events.len() == 1);
    assert!(events[0].event_id() == id3);

    // get_events_since with cursor at latest returns empty
    let events = deps
        .registry_change_repo
        .get_events_since(id3, u32::MAX)
        .await
        .unwrap();
    assert!(events.is_empty());
}

pub async fn test_registry_change_replay_and_broadcast(deps: &Deps) {
    let env_id = new_repo_uuid();
    let notifier = SqliteRegistryChangeNotifier::new(64, deps.registry_change_repo_for_notifier());
    let mut join_set = tokio::task::JoinSet::new();
    notifier.start_background_tasks(&mut join_set);

    // Insert some events in the DB (simulating past deployments)
    let id1 = deps
        .record_registry_change_event(NewRegistryChangeEvent::deployment_changed(env_id, 10, 10))
        .await;
    let id2 = deps
        .record_registry_change_event(NewRegistryChangeEvent::deployment_changed(env_id, 20, 20))
        .await;

    // Simulate replay from cursor: get_events_since(id1 - 1, u32::MAX) should include id1 and id2
    let replayed = deps
        .registry_change_repo
        .get_events_since(ChangeEventId(id1.0 - 1), u32::MAX)
        .await
        .unwrap();
    let our_events: Vec<_> = replayed
        .iter()
        .filter(|e| matches!(e, RegistryChangeEvent::DeploymentChanged { environment_id, .. } if *environment_id == env_id))
        .collect();
    assert!(our_events.len() == 2);
    assert!(matches!(
        &our_events[0],
        RegistryChangeEvent::DeploymentChanged {
            deployment_revision_id: 10,
            ..
        }
    ));
    assert!(matches!(
        &our_events[1],
        RegistryChangeEvent::DeploymentChanged {
            deployment_revision_id: 20,
            ..
        }
    ));

    // Subscribe to broadcast for live events
    let mut rx = notifier.subscribe();

    // Simulate a new deployment: record in DB and notify
    let id3 = deps
        .record_registry_change_event(NewRegistryChangeEvent::deployment_changed(env_id, 30, 30))
        .await;
    notifier.signal_new_events_available();

    // Verify we eventually receive the new live event.
    // Depending on local notifier cursor state, older events can still be emitted first.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    let received = loop {
        let now = tokio::time::Instant::now();
        assert!(now < deadline, "timed out waiting for event id {}", id3.0);

        match tokio::time::timeout(deadline - now, rx.recv())
            .await
            .expect("timeout while waiting for broadcast event")
        {
            Ok(next) if next.event_id() == id3 => break next,
            // The notifier replays the events of all tests on this database, and the channel
            // keeps the newest ones.
            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                panic!("broadcast channel closed")
            }
        }
    };
    assert!(matches!(
        received,
        RegistryChangeEvent::DeploymentChanged { environment_id, deployment_revision_id: 30, .. }
        if environment_id == env_id
    ));

    // Verify cursor-based replay from id2 only returns id3
    let replayed_from_id2 = deps
        .registry_change_repo
        .get_events_since(id2, u32::MAX)
        .await
        .unwrap();
    let our_events: Vec<_> = replayed_from_id2
        .iter()
        .filter(|e| matches!(e, RegistryChangeEvent::DeploymentChanged { environment_id, .. } if *environment_id == env_id))
        .collect();
    assert!(our_events.len() == 1);
    assert!(our_events[0].event_id() == id3);
    join_set.abort_all();
}

pub async fn test_registry_change_events_since_and_latest_id(deps: &Deps) {
    let env_id = new_repo_uuid();

    // Insert events
    let id1 = deps
        .record_registry_change_event(NewRegistryChangeEvent::deployment_changed(env_id, 10, 10))
        .await;
    let id2 = deps
        .record_registry_change_event(NewRegistryChangeEvent::deployment_changed(env_id, 20, 20))
        .await;

    // A cursor before the events returns them
    let events = deps
        .registry_change_repo
        .get_events_since(ChangeEventId(id1.0 - 1), u32::MAX)
        .await
        .unwrap();
    let our_events: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, RegistryChangeEvent::DeploymentChanged { environment_id, .. } if *environment_id == env_id))
        .collect();
    assert!(!our_events.is_empty());

    // After latest cursor: get_events_since(id2, u32::MAX) returns empty for our env
    let events_after_latest = deps
        .registry_change_repo
        .get_events_since(id2, u32::MAX)
        .await
        .unwrap();
    let our_events: Vec<_> = events_after_latest
        .iter()
        .filter(|e| matches!(e, RegistryChangeEvent::DeploymentChanged { environment_id, .. } if *environment_id == env_id))
        .collect();
    assert!(our_events.is_empty());

    let latest = deps
        .registry_change_repo
        .get_latest_event_id()
        .await
        .unwrap();
    assert!(latest.is_some());
    let latest_id = latest.unwrap();
    // Other tests can insert later events, so the latest number is at least id2
    assert!(latest_id >= id2);

    // An older cursor still returns the events after it
    if id1.0 > 2 {
        let old_cursor = ChangeEventId(id1.0 - 2);
        let events = deps
            .registry_change_repo
            .get_events_since(old_cursor, u32::MAX)
            .await
            .unwrap();
        assert!(!events.is_empty());
    }
}

pub async fn test_registry_change_cleanup(deps: &Deps) {
    let env_id = new_repo_uuid();

    // Record an event
    let id = deps
        .record_registry_change_event(NewRegistryChangeEvent::deployment_changed(env_id, 1, 1))
        .await;

    // Cleanup with large retention should not delete the freshly created event
    let deleted = deps
        .registry_change_repo
        .cleanup_old_events(3600)
        .await
        .unwrap();
    assert!(deleted == 0);

    // Verify our specific event still exists by querying events since id-1
    let events = deps
        .registry_change_repo
        .get_events_since(ChangeEventId(id.0 - 1), u32::MAX)
        .await
        .unwrap();
    assert!(
        events.iter().any(|e| e.event_id() == id),
        "our event should still exist after cleanup with large retention"
    );
}

pub async fn test_registry_change_rollback_leaves_no_gap(deps: &Deps) {
    let first = deps
        .record_registry_change_event(NewRegistryChangeEvent::account_changed(new_repo_uuid()))
        .await;

    let event = NewRegistryChangeEvent::account_changed(new_repo_uuid());
    match &deps.test_db {
        TestDb::Postgres(pool) => {
            let mut tx = pool
                .with_rw("test", "registry_change_rollback")
                .begin()
                .await
                .unwrap();
            DbRegistryChangeRepo::<PostgresPool>::create_change_event_in_tx(&mut tx, &event)
                .await
                .unwrap();
            tx.rollback().await.unwrap();
        }
        TestDb::Sqlite(pool) => {
            let mut tx = pool
                .with_rw("test", "registry_change_rollback")
                .begin()
                .await
                .unwrap();
            DbRegistryChangeRepo::<SqlitePool>::create_change_event_in_tx(&mut tx, &event)
                .await
                .unwrap();
            tx.rollback().await.unwrap();
        }
    }

    let next = deps
        .record_registry_change_event(NewRegistryChangeEvent::account_changed(new_repo_uuid()))
        .await;

    assert_eq!(next, ChangeEventId(first.0 + 1));
    assert_eq!(
        deps.registry_change_repo
            .get_watermark()
            .await
            .unwrap()
            .committed,
        next
    );
}

pub async fn test_registry_change_concurrent_writers_take_consecutive_numbers(deps: &Deps) {
    let baseline = deps
        .registry_change_repo
        .get_watermark()
        .await
        .unwrap()
        .committed;

    let mut ids = join_all((0..16).map(|_| {
        deps.record_registry_change_event(NewRegistryChangeEvent::account_changed(new_repo_uuid()))
    }))
    .await;
    ids.sort();

    let expected: Vec<_> = (1..=16).map(|n| ChangeEventId(baseline.0 + n)).collect();
    assert_eq!(ids, expected);
    let stored: Vec<_> = deps
        .registry_change_repo
        .get_events_since(baseline, u32::MAX)
        .await
        .unwrap()
        .iter()
        .map(|event| event.event_id())
        .collect();
    assert_eq!(stored, expected);
}

pub async fn test_registry_change_cleanup_keeps_committed_and_removal_numbers(deps: &Deps) {
    let removal = deps
        .record_registry_change_event(NewRegistryChangeEvent::account_tokens_invalidated(
            new_repo_uuid(),
        ))
        .await;
    let committed = deps
        .record_registry_change_event(NewRegistryChangeEvent::deployment_changed(
            new_repo_uuid(),
            1,
            1,
        ))
        .await;
    assert!(committed > removal);
    let backdate = "UPDATE registry_change_events SET changed_at = '2000-01-01T00:00:00.000Z'";
    match &deps.test_db {
        TestDb::Postgres(pool) => {
            pool.with_rw("test", "backdate_registry_changes")
                .execute(sqlx::query(backdate))
                .await
                .unwrap();
        }
        TestDb::Sqlite(pool) => {
            pool.with_rw("test", "backdate_registry_changes")
                .execute(sqlx::query(backdate))
                .await
                .unwrap();
        }
    }

    assert!(
        deps.registry_change_repo
            .cleanup_old_events(3600)
            .await
            .unwrap()
            > 0
    );

    assert!(
        deps.registry_change_repo
            .get_events_since(ChangeEventId(0), u32::MAX)
            .await
            .unwrap()
            .is_empty()
    );
    let watermark = deps.registry_change_repo.get_watermark().await.unwrap();
    assert_eq!(watermark.committed, committed);
    assert_eq!(watermark.pending_fence, removal);

    let next = deps
        .record_registry_change_event(NewRegistryChangeEvent::deployment_changed(
            new_repo_uuid(),
            2,
            2,
        ))
        .await;
    assert_eq!(next, ChangeEventId(committed.0 + 1));
    assert_eq!(
        deps.registry_change_repo
            .get_watermark()
            .await
            .unwrap()
            .pending_fence,
        removal
    );
}

/// The first registry stores its lease policy. A registry with another lease or margin fails to
/// claim it, and the stored policy stays.
pub async fn test_registry_change_lease_policy_is_stored_once(deps: &Deps) {
    use golem_registry_service::config::RegistryLeaseConfig;
    use golem_registry_service::services::registry_change_notifier::claim_lease_policy;

    let repo = deps.registry_change_repo.as_ref();
    let policy = RegistryLeaseConfig::default();
    claim_lease_policy(repo, &policy).await.unwrap();
    claim_lease_policy(repo, &policy).await.unwrap();

    let shorter = RegistryLeaseConfig {
        lease_duration: std::time::Duration::from_secs(4),
        ..policy.clone()
    };
    let conflict = claim_lease_policy(repo, &shorter).await.unwrap_err();
    assert!(conflict.to_string().contains("lease_duration 5000 ms"));
    let wider_margin = RegistryLeaseConfig {
        clock_rate_margin: std::time::Duration::from_millis(200),
        ..policy.clone()
    };
    assert!(claim_lease_policy(repo, &wider_margin).await.is_err());
    claim_lease_policy(repo, &policy).await.unwrap();
}

pub async fn test_registry_change_card_events_round_trip(deps: &Deps) {
    let holder = Pair::new("https://login.acme.example", "subject \"with\" quotes");
    let (agent_id, fingerprint) = agent_v2();
    let stored = v2::CardId::Stored(Uuid::new_v4());
    let initial = v2::CardId::Initial {
        holder: holder.clone(),
        declared_by: v2::TypeOrTool::Tool {
            environment_id: EnvironmentId(Uuid::new_v4()),
            tool_name: ToolName::try_from("pdf").unwrap(),
        },
    };
    let narrowing = v2::CardId::Narrowing {
        agent_id,
        fingerprint,
        entry: OplogIndex::from_u64(7),
    };
    let account_id = AccountId(Uuid::new_v4());
    let token_id = golem_common::model::auth::TokenId(Uuid::new_v4());
    let card_token_id = golem_common::base_model::authority::CardTokenId(Uuid::new_v4());
    let limit_target = v2::LimitTarget::Tool {
        environment_id: EnvironmentId(Uuid::new_v4()),
        tool_name: ToolName::try_from("search").unwrap(),
    };

    let events = vec![
        NewRegistryChangeEvent::wallet_card_installed(holder.clone(), stored.clone()),
        NewRegistryChangeEvent::wallet_card_uninstalled(holder.clone(), stored.clone()),
        NewRegistryChangeEvent::card_tombstoned(stored.clone()),
        NewRegistryChangeEvent::card_tombstoned(initial.clone()),
        NewRegistryChangeEvent::card_tombstoned(narrowing.clone()),
        NewRegistryChangeEvent::card_token_revoked(card_token_id),
        NewRegistryChangeEvent::account_token_revoked(account_id, token_id),
        NewRegistryChangeEvent::card_limit_changed(limit_target.clone()),
        NewRegistryChangeEvent::card_declarations_changed(),
    ];
    let mut ids = Vec::new();
    for event in events {
        ids.push(deps.record_registry_change_event(event).await);
    }

    let read = deps
        .registry_change_repo
        .get_events_since(ChangeEventId(ids[0].0 - 1), u32::MAX)
        .await
        .unwrap();
    let expected = vec![
        RegistryChangeEvent::WalletCardInstalled {
            event_id: ids[0],
            holder: holder.clone(),
            card_id: stored.clone(),
        },
        RegistryChangeEvent::WalletCardUninstalled {
            event_id: ids[1],
            holder,
            card_id: stored.clone(),
        },
        RegistryChangeEvent::CardTombstoned {
            event_id: ids[2],
            card_id: stored,
        },
        RegistryChangeEvent::CardTombstoned {
            event_id: ids[3],
            card_id: initial,
        },
        RegistryChangeEvent::CardTombstoned {
            event_id: ids[4],
            card_id: narrowing,
        },
        RegistryChangeEvent::CardTokenRevoked {
            event_id: ids[5],
            token_id: card_token_id,
        },
        RegistryChangeEvent::AccountTokenRevoked {
            event_id: ids[6],
            account_id,
            token_id,
        },
        RegistryChangeEvent::CardLimitChanged {
            event_id: ids[7],
            target: limit_target,
        },
        RegistryChangeEvent::CardDeclarationsChanged { event_id: ids[8] },
    ];
    assert_eq!(read, expected);
    assert_eq!(
        deps.registry_change_repo
            .get_watermark()
            .await
            .unwrap()
            .pending_fence,
        ids[8]
    );
}

async fn execute_test_statement(deps: &Deps, statement: &str) {
    match &deps.test_db {
        TestDb::Postgres(pool) => {
            pool.with_rw("test", "card_store_event_trigger")
                .execute(sqlx::query(statement))
                .await
                .unwrap();
        }
        TestDb::Sqlite(pool) => {
            pool.with_rw("test", "card_store_event_trigger")
                .execute(sqlx::query(statement))
                .await
                .unwrap();
        }
    }
}

/// The card-store events after `since` that name one of `card_ids`, in journal order.
async fn card_store_events(
    deps: &Deps,
    since: ChangeEventId,
    card_ids: &[&v2::CardId],
) -> Vec<String> {
    deps.registry_change_repo
        .get_events_since(since, u32::MAX)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match event {
            RegistryChangeEvent::WalletCardInstalled {
                holder, card_id, ..
            } if card_ids.contains(&&card_id) => Some(format!("installed {card_id} for {holder}")),
            RegistryChangeEvent::WalletCardUninstalled {
                holder, card_id, ..
            } if card_ids.contains(&&card_id) => {
                Some(format!("uninstalled {card_id} for {holder}"))
            }
            RegistryChangeEvent::CardTombstoned { card_id, .. } if card_ids.contains(&&card_id) => {
                Some(format!("tombstoned {card_id}"))
            }
            _ => None,
        })
        .collect()
}

pub async fn test_registry_change_lease_card_store_writes_its_events(deps: &Deps) {
    let (store, issuer) = card_store_v2(deps);
    let bob = person_pair();
    let card = stored_card_v2(Vec::new());
    let (agent_id, fingerprint) = agent_v2();
    let initial = v2::CardId::Initial {
        holder: tool_pair(&issuer),
        declared_by: v2::TypeOrTool::Tool {
            environment_id: EnvironmentId(Uuid::new_v4()),
            tool_name: ToolName::try_from("pdf").unwrap(),
        },
    };
    let narrowing = v2::CardId::Narrowing {
        agent_id,
        fingerprint,
        entry: OplogIndex::from_u64(3),
    };
    let start = deps
        .registry_change_repo
        .get_watermark()
        .await
        .unwrap()
        .committed;

    store.store(card.clone()).await.unwrap();
    store.install(&bob, &card.id).await.unwrap();
    store.install(&bob, &card.id).await.unwrap();
    assert!(store.uninstall(&bob, &card.id).await.unwrap());
    assert!(!store.uninstall(&bob, &card.id).await.unwrap());
    assert!(store.revoke(&card.id).await.unwrap());
    assert!(!store.revoke(&card.id).await.unwrap());
    assert!(store.revoke(&initial).await.unwrap());
    assert!(!store.revoke(&initial).await.unwrap());
    assert!(store.revoke(&narrowing).await.unwrap());

    assert_eq!(
        card_store_events(deps, start, &[&card.id, &initial, &narrowing]).await,
        vec![
            format!("installed {} for {bob}", card.id),
            format!("uninstalled {} for {bob}", card.id),
            format!("tombstoned {}", card.id),
            format!("tombstoned {initial}"),
            format!("tombstoned {narrowing}"),
        ]
    );
}

pub async fn test_registry_change_lease_card_store_keeps_no_change_without_its_event(deps: &Deps) {
    let (store, _) = card_store_v2(deps);
    let bob = person_pair();
    let alice = person_pair();
    let card = stored_card_v2(Vec::new());
    store.store(card.clone()).await.unwrap();
    store.install(&bob, &card.id).await.unwrap();
    let start = deps
        .registry_change_repo
        .get_watermark()
        .await
        .unwrap()
        .committed;

    // A trigger refuses every journal row of this card, so each mutation of it fails at its event.
    let name = format!("refuse_card_event_{}", Uuid::new_v4().simple());
    let card_text = card.id.to_string();
    let (create, remove): (Vec<String>, Vec<String>) = match &deps.test_db {
        TestDb::Postgres(_) => (
            vec![
                format!(
                    "CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.card_id = '{card_text}' THEN RAISE EXCEPTION 'refused'; END IF; RETURN NEW; END $$"
                ),
                format!(
                    "CREATE TRIGGER {name} BEFORE INSERT ON registry_change_events FOR EACH ROW EXECUTE FUNCTION {name}()"
                ),
            ],
            vec![
                format!("DROP TRIGGER {name} ON registry_change_events"),
                format!("DROP FUNCTION {name}()"),
            ],
        ),
        TestDb::Sqlite(_) => (
            vec![format!(
                "CREATE TRIGGER {name} BEFORE INSERT ON registry_change_events WHEN NEW.card_id = '{card_text}' BEGIN SELECT RAISE(ABORT, 'refused'); END"
            )],
            vec![format!("DROP TRIGGER {name}")],
        ),
    };
    for statement in &create {
        execute_test_statement(deps, statement).await;
    }

    let refused = (
        store.install(&alice, &card.id).await.is_err(),
        store.uninstall(&bob, &card.id).await.is_err(),
        store.revoke(&card.id).await.is_err(),
    );

    for statement in &remove {
        execute_test_statement(deps, statement).await;
    }
    assert_eq!(refused, (true, true, true));
    assert_eq!(store.wallet(&alice).await.unwrap(), Vec::new());
    assert_eq!(store.wallet(&bob).await.unwrap(), vec![card.clone()]);
    assert!(!store.is_revoked(&card).await.unwrap());
    assert_eq!(
        card_store_events(deps, start, &[&card.id]).await,
        Vec::<String>::new()
    );
}

pub async fn test_registry_change_lease_card_store_removals_wait_for_the_fence(deps: &Deps) {
    let lease = golem_registry_service::config::RegistryLeaseConfig {
        lease_duration: std::time::Duration::from_millis(1900),
        clock_rate_margin: std::time::Duration::from_millis(100),
        ..Default::default()
    };
    let wait = lease.removal_wait();
    let (store, _) = card_store_v2_with_lease(deps, &lease);
    let store = Arc::new(store);
    let bob = person_pair();
    let card = stored_card_v2(Vec::new());
    store.store(card.clone()).await.unwrap();

    let started = std::time::Instant::now();
    store.install(&bob, &card.id).await.unwrap();
    assert!(
        started.elapsed() < wait,
        "the installation waited for the fence"
    );

    let first = tokio::spawn({
        let store = store.clone();
        let card_id = card.id.clone();
        async move {
            let started = std::time::Instant::now();
            let live = store.revoke(&card_id).await.unwrap();
            (live, started.elapsed())
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let started = std::time::Instant::now();
    let retry = store.revoke(&card.id).await.unwrap();
    let retry_elapsed = started.elapsed();
    let (first_live, first_elapsed) = first.await.unwrap();
    assert_eq!((first_live, retry), (true, false));
    assert!(
        first_elapsed >= wait,
        "the revoke returned after {first_elapsed:?}"
    );
    assert!(
        retry_elapsed >= wait,
        "the retry returned after {retry_elapsed:?}"
    );

    let other = person_pair();
    let started = std::time::Instant::now();
    assert!(!store.uninstall(&other, &card.id).await.unwrap());
    assert!(
        started.elapsed() >= wait,
        "the uninstall of an absent card skipped the fence"
    );
}

pub async fn test_registry_change_mixed_event_types(deps: &Deps) {
    let env_id = new_repo_uuid();
    let account_id = new_repo_uuid();
    let grantee_id = new_repo_uuid();

    let baseline = deps
        .registry_change_repo
        .get_latest_event_id()
        .await
        .unwrap()
        .unwrap_or(ChangeEventId(0));

    // Record deployment changed event
    let id1 = deps
        .record_registry_change_event(NewRegistryChangeEvent::deployment_changed(env_id, 1, 1))
        .await;

    // Record account tokens invalidated event
    let _id2 = deps
        .record_registry_change_event(NewRegistryChangeEvent::account_tokens_invalidated(
            account_id,
        ))
        .await;

    // Record environment permissions changed event
    let _id3 = deps
        .record_registry_change_event(NewRegistryChangeEvent::environment_permissions_changed(
            env_id, grantee_id,
        ))
        .await;

    // Fetch all events since baseline
    let events = deps
        .registry_change_repo
        .get_events_since(baseline, u32::MAX)
        .await
        .unwrap();
    let our_events: Vec<_> = events.iter().filter(|e| e.event_id() >= id1).collect();
    assert_eq!(our_events.len(), 3);

    // Verify deployment event
    assert!(matches!(
        &our_events[0],
        RegistryChangeEvent::DeploymentChanged { environment_id, deployment_revision_id: 1, .. }
        if *environment_id == env_id
    ));

    // Verify account tokens event
    assert!(matches!(
        &our_events[1],
        RegistryChangeEvent::AccountTokensInvalidated { account_id: aid, .. }
        if *aid == account_id
    ));

    // Verify permissions event
    assert!(matches!(
        &our_events[2],
        RegistryChangeEvent::EnvironmentPermissionsChanged { environment_id, grantee_account_id, .. }
        if *environment_id == env_id && *grantee_account_id == grantee_id
    ));
}

pub async fn test_mcp_http_policy(deps: &Deps) {
    use golem_common::model::card::owner::EmptyOwnerPattern;
    use golem_common::model::card::recipient::RecipientPattern;
    use golem_common::model::card::{
        ClassPermissionPattern, EffectiveSurface, EnvironmentSecuritySchemeResourcePattern,
        EnvironmentSecuritySchemeVerb, NetworkResourcePattern, NetworkVerb, PortPattern,
    };
    use golem_common::model::environment::Environment;
    use golem_common::model::security_scheme::SecuritySchemeName;
    use golem_mcp_import::transport::TransportError;
    use golem_mcp_import::transport::sender::HttpPolicy;
    use golem_registry_service::services::account_usage::error::AccountUsageError;
    use golem_registry_service::services::mcp_oauth::McpOAuthError;
    use golem_registry_service::services::mcp_oauth::http_policy::McpHttpPolicy;
    use golem_service_base::model::auth::AuthCtx;
    use golem_service_base::repo::SqlDateTime;

    let owner = deps.create_account().await;
    let operator = deps.create_account().await;
    let owner_id = AccountId(owner.revision.account_id);
    let app = deps.create_application(owner_id.0).await;
    let environment: Environment = deps
        .create_env(app.revision.application_id)
        .await
        .try_into()
        .unwrap();
    let usage = Arc::new(deps.account_usage_service());
    let recipient = RecipientPattern::Account {
        account: AccountEmail::new(&owner.revision.email),
    };
    let network = PermissionPattern::Network(ClassPermissionPattern {
        verb: Some(NetworkVerb::Connect),
        owner: EmptyOwnerPattern,
        recipient: recipient.clone(),
        resource: NetworkResourcePattern::host_port("allowed.example", PortPattern::single(443)),
    });
    let auth = AuthCtx::agent_with_effective_surface(
        owner_id,
        AccountEmail::new(&owner.revision.email),
        EffectiveSurface::from_grants(&[network], &[], &[], &[], &recipient).unwrap(),
    );
    let mut runtime = McpHttpPolicy::runtime(auth.clone(), &environment, usage.clone()).unwrap();
    let allowed = "https://Allowed.Example./mcp".parse().unwrap();
    for denied in [
        "https://other.example/mcp",
        "https://allowed.example:8443/mcp",
    ] {
        assert!(matches!(
            runtime.admit(&denied.parse().unwrap()).await,
            Err(McpOAuthError::Transport(TransportError::Denied))
        ));
    }
    runtime.authorize(&allowed).unwrap();
    runtime.authorize(&allowed).unwrap();
    let mut stored = deps
        .account_usage_repo
        .get(owner_id.0, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.usage(UsageType::MonthlyHttpCalls), 0);
    assert!(stored.add_change(UsageType::MonthlyHttpCalls, 4998));
    deps.account_usage_repo.add(&stored).await.unwrap();
    runtime.admit(&allowed).await.unwrap();

    // Collaborator consent needs scheme Update, not an agent network grant.
    let scheme = SecuritySchemeName("oauth".into());
    assert!(McpHttpPolicy::operator(&auth, &environment, &scheme, usage.clone()).is_err());
    let operator_id = AccountId(operator.revision.account_id);
    let recipient = RecipientPattern::Account {
        account: AccountEmail::new(&operator.revision.email),
    };
    let grant = PermissionPattern::EnvironmentSecurityScheme(ClassPermissionPattern {
        verb: Some(EnvironmentSecuritySchemeVerb::Update),
        owner: EnvironmentOwnerPattern::Environment {
            account: AccountEmail::new(&owner.revision.email),
            application: environment.application_name.clone(),
            environment: environment.name.clone(),
        },
        recipient: recipient.clone(),
        resource: EnvironmentSecuritySchemeResourcePattern::Any,
    });
    let operator_auth = AuthCtx::agent_with_effective_surface(
        operator_id,
        AccountEmail::new(&operator.revision.email),
        EffectiveSurface::from_grants(&[grant], &[], &[], &[], &recipient).unwrap(),
    );
    let mut consent =
        McpHttpPolicy::operator(&operator_auth, &environment, &scheme, usage.clone()).unwrap();
    consent
        .admit(&"https://issuer.example/token".parse().unwrap())
        .await
        .unwrap();
    assert!(matches!(
        McpHttpPolicy::runtime(operator_auth, &environment, usage.clone()),
        Err(McpOAuthError::OwnerMismatch)
    ));
    assert!(matches!(
        McpHttpPolicy::runtime(AuthCtx::System, &environment, usage.clone()),
        Err(McpOAuthError::Transport(TransportError::Denied))
    ));
    for policy in [&mut runtime, &mut consent] {
        assert!(matches!(
            policy.admit(&allowed).await,
            Err(McpOAuthError::AccountUsage(
                AccountUsageError::LimitExceeded(_)
            ))
        ));
    }
    let stored = deps
        .account_usage_repo
        .get(owner_id.0, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.usage(UsageType::MonthlyHttpCalls), 5000);
    assert_eq!(stored.usage(UsageType::MonthlyRpcCalls), 0);
    let stored = deps
        .account_usage_repo
        .get(operator_id.0, &SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.usage(UsageType::MonthlyHttpCalls), 0);
    assert!(matches!(
        usage.record_http_call(AccountId::new()).await,
        Err(AccountUsageError::AccountNotfound(_))
    ));
}

pub async fn test_update_http_call_counts(deps: &Deps) {
    use golem_common::model::account::AccountId;
    use golem_registry_service::services::account_usage::ResourceUsageUpdate;
    use golem_service_base::model::auth::AuthCtx;
    use std::collections::HashMap;

    let user = deps.create_account().await;
    let account_id = AccountId(user.revision.account_id);
    let svc = deps.account_usage_service();

    // Empty updates → no accounts in the response.
    let initial = svc
        .update_resource_usage(
            HashMap::<AccountId, ResourceUsageUpdate>::new(),
            &AuthCtx::System,
        )
        .await
        .unwrap();
    assert!(initial.0.is_empty());

    // Recording 10 HTTP calls reduces available by 10.
    let mut updates = HashMap::new();
    updates.insert(
        account_id,
        ResourceUsageUpdate {
            period: AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 0,
            monthly_policy_revision: 0,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
            fuel_delta: 0,
            http_call_count_delta: 10,
            rpc_call_count_delta: 0,
            durable_storage_byte_seconds_delta: 0,
            ephemeral_storage_byte_seconds_delta: 0,
            memory_gb_seconds_delta: 0,
            blob_storage_bytes_delta: 0,
            metering: golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        },
    );
    let result = svc
        .update_resource_usage(updates, &AuthCtx::System)
        .await
        .unwrap();
    let limits = result
        .0
        .get(&account_id)
        .expect("account must be in response");
    check!(
        limits.available_http_calls == 4990,
        "expected 4990, got {}",
        limits.available_http_calls
    );
    // RPC should be untouched.
    check!(
        limits.available_rpc_calls == 5000,
        "expected RPC untouched at 5000, got {}",
        limits.available_rpc_calls
    );

    // Exactly reaching the limit returns 0.
    let mut updates = HashMap::new();
    updates.insert(
        account_id,
        ResourceUsageUpdate {
            period: AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 0,
            monthly_policy_revision: 0,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
            fuel_delta: 0,
            http_call_count_delta: 4990,
            rpc_call_count_delta: 0,
            durable_storage_byte_seconds_delta: 0,
            ephemeral_storage_byte_seconds_delta: 0,
            memory_gb_seconds_delta: 0,
            blob_storage_bytes_delta: 0,
            metering: golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        },
    );
    let result = svc
        .update_resource_usage(updates, &AuthCtx::System)
        .await
        .unwrap();
    let limits = result.0.get(&account_id).unwrap();
    check!(
        limits.available_http_calls == 0,
        "expected 0 at limit, got {}",
        limits.available_http_calls
    );

    // Slightly exceeding the limit is allowed (optimistic) — saturates at 0, not an error.
    let mut updates = HashMap::new();
    updates.insert(
        account_id,
        ResourceUsageUpdate {
            period: AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 0,
            monthly_policy_revision: 0,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
            fuel_delta: 0,
            http_call_count_delta: 1,
            rpc_call_count_delta: 0,
            durable_storage_byte_seconds_delta: 0,
            ephemeral_storage_byte_seconds_delta: 0,
            memory_gb_seconds_delta: 0,
            blob_storage_bytes_delta: 0,
            metering: golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        },
    );
    let result = svc
        .update_resource_usage(updates, &AuthCtx::System)
        .await
        .unwrap();
    let limits = result.0.get(&account_id).unwrap();
    check!(
        limits.available_http_calls == 0,
        "available_http_calls should saturate at 0, got {}",
        limits.available_http_calls
    );

    let mut updates = HashMap::new();
    updates.insert(
        account_id,
        ResourceUsageUpdate {
            period: AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 0,
            monthly_policy_revision: 0,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
            fuel_delta: 0,
            http_call_count_delta: 0,
            rpc_call_count_delta: 0,
            durable_storage_byte_seconds_delta: 123,
            ephemeral_storage_byte_seconds_delta: 456,
            memory_gb_seconds_delta: 12,
            blob_storage_bytes_delta: 0,
            metering: golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        },
    );
    let result = svc
        .update_resource_usage(updates, &AuthCtx::System)
        .await
        .unwrap();
    assert_eq!(
        result
            .0
            .get(&account_id)
            .unwrap()
            .monthly_policy
            .available_memory_gb_seconds,
        5988
    );

    let mut updates = HashMap::new();
    updates.insert(
        account_id,
        ResourceUsageUpdate {
            period: AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 0,
            monthly_policy_revision: 0,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
            fuel_delta: 0,
            http_call_count_delta: 0,
            rpc_call_count_delta: 0,
            durable_storage_byte_seconds_delta: 10,
            ephemeral_storage_byte_seconds_delta: 20,
            memory_gb_seconds_delta: 3,
            blob_storage_bytes_delta: 0,
            metering: golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        },
    );
    let result = svc
        .update_resource_usage(updates, &AuthCtx::System)
        .await
        .unwrap();
    assert_eq!(
        result
            .0
            .get(&account_id)
            .unwrap()
            .monthly_policy
            .available_memory_gb_seconds,
        5985
    );

    let usage = deps
        .account_usage_repo
        .get(account_id.0, &golem_service_base::repo::SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        usage.usage(
            golem_registry_service::repo::model::account_usage::UsageType::MonthlyDurableAgentStorageByteSeconds
        ),
        133
    );
    assert_eq!(
        usage.usage(
            golem_registry_service::repo::model::account_usage::UsageType::MonthlyEphemeralStorageByteSeconds
        ),
        476
    );
    assert_eq!(usage.usage(UsageType::MonthlyMemoryGbSeconds), 15);
}

pub async fn test_update_rpc_call_counts(deps: &Deps) {
    use golem_common::model::account::AccountId;
    use golem_registry_service::services::account_usage::ResourceUsageUpdate;
    use golem_service_base::model::auth::AuthCtx;
    use std::collections::HashMap;

    let user = deps.create_account().await;
    let account_id = AccountId(user.revision.account_id);
    let svc = deps.account_usage_service();

    // Empty updates → no accounts in the response.
    let initial = svc
        .update_resource_usage(
            HashMap::<AccountId, ResourceUsageUpdate>::new(),
            &AuthCtx::System,
        )
        .await
        .unwrap();
    assert!(initial.0.is_empty());

    // Recording 100 RPC calls reduces available by 100.
    let mut updates = HashMap::new();
    updates.insert(
        account_id,
        ResourceUsageUpdate {
            period: AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 0,
            monthly_policy_revision: 0,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
            fuel_delta: 0,
            http_call_count_delta: 0,
            rpc_call_count_delta: 100,
            durable_storage_byte_seconds_delta: 0,
            ephemeral_storage_byte_seconds_delta: 0,
            memory_gb_seconds_delta: 0,
            blob_storage_bytes_delta: 0,
            metering: golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        },
    );
    let result = svc
        .update_resource_usage(updates, &AuthCtx::System)
        .await
        .unwrap();
    let limits = result
        .0
        .get(&account_id)
        .expect("account must be in response");
    check!(
        limits.available_rpc_calls == 4900,
        "expected 4900, got {}",
        limits.available_rpc_calls
    );
    // HTTP should be untouched.
    check!(
        limits.available_http_calls == 5000,
        "expected HTTP untouched at 5000, got {}",
        limits.available_http_calls
    );

    // Exactly reaching the limit returns 0.
    let mut updates = HashMap::new();
    updates.insert(
        account_id,
        ResourceUsageUpdate {
            period: AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 0,
            monthly_policy_revision: 0,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
            fuel_delta: 0,
            http_call_count_delta: 0,
            rpc_call_count_delta: 4900,
            durable_storage_byte_seconds_delta: 0,
            ephemeral_storage_byte_seconds_delta: 0,
            memory_gb_seconds_delta: 0,
            blob_storage_bytes_delta: 0,
            metering: golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        },
    );
    let result = svc
        .update_resource_usage(updates, &AuthCtx::System)
        .await
        .unwrap();
    let limits = result.0.get(&account_id).unwrap();
    check!(
        limits.available_rpc_calls == 0,
        "expected 0 at limit, got {}",
        limits.available_rpc_calls
    );

    // Slightly exceeding the limit is allowed (optimistic) — saturates at 0, not an error.
    let mut updates = HashMap::new();
    updates.insert(
        account_id,
        ResourceUsageUpdate {
            period: AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 0,
            monthly_policy_revision: 0,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
            fuel_delta: 0,
            http_call_count_delta: 0,
            rpc_call_count_delta: 1,
            durable_storage_byte_seconds_delta: 0,
            ephemeral_storage_byte_seconds_delta: 0,
            memory_gb_seconds_delta: 0,
            blob_storage_bytes_delta: 0,
            metering: golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        },
    );
    let result = svc
        .update_resource_usage(updates, &AuthCtx::System)
        .await
        .unwrap();
    let limits = result.0.get(&account_id).unwrap();
    check!(
        limits.available_rpc_calls == 0,
        "available_rpc_calls should saturate at 0, got {}",
        limits.available_rpc_calls
    );
}

pub async fn test_update_call_counts_batch(deps: &Deps) {
    use golem_common::model::account::AccountId;
    use golem_registry_service::services::account_usage::ResourceUsageUpdate;
    use golem_service_base::model::auth::AuthCtx;
    use std::collections::HashMap;

    let svc = deps.account_usage_service();
    let a1 = AccountId(deps.create_account().await.revision.account_id);
    let a2 = AccountId(deps.create_account().await.revision.account_id);
    let a3 = AccountId(deps.create_account().await.revision.account_id);
    let a4 = AccountId(deps.create_account().await.revision.account_id);

    // HTTP batch — multiple accounts in one call.
    let mut http_updates = HashMap::new();
    http_updates.insert(
        a1,
        ResourceUsageUpdate {
            period: AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 0,
            monthly_policy_revision: 0,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
            fuel_delta: 0,
            http_call_count_delta: 50,
            rpc_call_count_delta: 0,
            durable_storage_byte_seconds_delta: 0,
            ephemeral_storage_byte_seconds_delta: 0,
            memory_gb_seconds_delta: 0,
            blob_storage_bytes_delta: 0,
            metering: golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        },
    );
    http_updates.insert(
        a2,
        ResourceUsageUpdate {
            period: AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 0,
            monthly_policy_revision: 0,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
            fuel_delta: 0,
            http_call_count_delta: 200,
            rpc_call_count_delta: 0,
            durable_storage_byte_seconds_delta: 0,
            ephemeral_storage_byte_seconds_delta: 0,
            memory_gb_seconds_delta: 0,
            blob_storage_bytes_delta: 0,
            metering: golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        },
    );
    let result = svc
        .update_resource_usage(http_updates, &AuthCtx::System)
        .await
        .unwrap();
    check!(
        result.0.get(&a1).unwrap().available_http_calls == 4950,
        "a1: expected 4950"
    );
    check!(
        result.0.get(&a2).unwrap().available_http_calls == 4800,
        "a2: expected 4800"
    );
    // Accounts not in the batch are absent from the response.
    assert!(
        !result.0.contains_key(&a3),
        "a3 should not appear in HTTP response"
    );

    // RPC batch — different accounts, same call.
    let mut rpc_updates = HashMap::new();
    rpc_updates.insert(
        a3,
        ResourceUsageUpdate {
            period: AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 0,
            monthly_policy_revision: 0,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
            fuel_delta: 0,
            http_call_count_delta: 0,
            rpc_call_count_delta: 300,
            durable_storage_byte_seconds_delta: 0,
            ephemeral_storage_byte_seconds_delta: 0,
            memory_gb_seconds_delta: 0,
            blob_storage_bytes_delta: 0,
            metering: golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        },
    );
    rpc_updates.insert(
        a4,
        ResourceUsageUpdate {
            period: AccountUsagePeriod::current(),
            monthly_usage_mode_revision: 0,
            monthly_policy_revision: 0,
            memory_byte_nanoseconds_remainder: 0,
            durable_storage_byte_nanoseconds_remainder: 0,
            ephemeral_storage_byte_nanoseconds_remainder: 0,
            fuel_delta: 0,
            http_call_count_delta: 0,
            rpc_call_count_delta: 1000,
            durable_storage_byte_seconds_delta: 0,
            ephemeral_storage_byte_seconds_delta: 0,
            memory_gb_seconds_delta: 0,
            blob_storage_bytes_delta: 0,
            metering: golem_service_base::clients::registry::ResourceUsageMetering::all_enabled(),
        },
    );
    let result = svc
        .update_resource_usage(rpc_updates, &AuthCtx::System)
        .await
        .unwrap();
    check!(
        result.0.get(&a3).unwrap().available_rpc_calls == 4700,
        "a3: expected 4700"
    );
    check!(
        result.0.get(&a4).unwrap().available_rpc_calls == 4000,
        "a4: expected 4000"
    );
    // HTTP budgets are untouched for accounts that only had RPC calls recorded.
    check!(
        result.0.get(&a3).unwrap().available_http_calls == 5000,
        "a3: HTTP should be untouched"
    );
    check!(
        result.0.get(&a4).unwrap().available_http_calls == 5000,
        "a4: HTTP should be untouched"
    );
    // a1/a2 (HTTP-only) are absent from the RPC response.
    assert!(
        !result.0.contains_key(&a1),
        "a1 should not appear in RPC response"
    );
    assert!(
        !result.0.contains_key(&a2),
        "a2 should not appear in RPC response"
    );
}

pub async fn missing_security_retains_active_route_barrier(deps: &Deps) {
    use golem_common::model::agent::AgentTypeName;
    use golem_common::model::component::{ComponentId, ComponentRevision};
    use golem_common::model::domain_registration::Domain;
    use golem_common::model::security_scheme::SecuritySchemeName;
    use golem_common::schema::{InputSchema, SchemaGraph, SchemaType};
    use golem_registry_service::model::api_definition::{
        UnboundCompiledRoute, UnboundRouteSecurity, UnboundSecuritySchemeRouteSecurity,
    };
    use golem_registry_service::repo::deployment::DeploymentRepo;
    use golem_registry_service::repo::domain_registration::{
        DbDomainRegistrationRepo, DomainRegistrationRepo,
    };
    use golem_registry_service::repo::model::audit::ImmutableAuditFields;
    use golem_registry_service::repo::model::deployment::{
        DeploymentCompiledRouteRecord, DeploymentRevisionCreationRecord,
    };
    use golem_registry_service::repo::model::domain_registration::DomainRegistrationRecord;
    use golem_registry_service::repo::model::hash::SqlBlake3Hash;
    use golem_registry_service::services::deployment::DeployedRoutesService;
    use golem_registry_service::services::registry_change_notifier::RequiresNotificationSignalExt;
    use golem_service_base::custom_api::{
        CompiledInputSchema, CorsOptions, MountAgent, MountBehaviour, MountFileSource, PathSegment,
        RouteBehaviour, RouteMatch, RouteSecurity,
    };
    use golem_service_base::repo::Blob;
    use std::sync::Arc;
    let (repo, domains, schemes): (
        Arc<dyn DeploymentRepo>,
        Box<dyn DomainRegistrationRepo>,
        Box<dyn SecuritySchemeRepo>,
    ) = match &deps.test_db {
        TestDb::Sqlite(pool) => (
            Arc::new(DbDeploymentRepo::logged(pool.clone())),
            Box::new(DbDomainRegistrationRepo::logged(pool.clone())),
            Box::new(DbSecuritySchemeRepo::logged(pool.clone())),
        ),
        TestDb::Postgres(pool) => (
            Arc::new(DbDeploymentRepo::logged(pool.clone())),
            Box::new(DbDomainRegistrationRepo::logged(pool.clone())),
            Box::new(DbSecuritySchemeRepo::logged(pool.clone())),
        ),
    };
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let domain = format!("{}.example.com", new_repo_uuid());
    let domain_registration_id = new_repo_uuid();
    domains
        .create(DomainRegistrationRecord {
            domain_registration_id,
            environment_id: env.revision.environment_id,
            domain: domain.clone(),
            audit: ImmutableAuditFields::new(owner.revision.account_id),
        })
        .await
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    let routes = [false, true]
        .into_iter()
        .enumerate()
        .map(|(id, protected)| {
            let route = UnboundCompiledRoute {
                domain: Domain(domain.clone()),
                route_id: id as i32,
                route_match: RouteMatch::MountPrefix,
                path: if protected {
                    vec![PathSegment::Literal {
                        value: "private".into(),
                    }]
                } else {
                    vec![]
                },
                behaviour: RouteBehaviour::Mount(MountBehaviour {
                    handler: None,
                    openapi_provider: None,
                    files: MountFileSource::Router {
                        agent: MountAgent {
                            component_id: ComponentId(new_repo_uuid()),
                            component_revision: ComponentRevision::INITIAL,
                            agent_type: AgentTypeName(format!("router{id}")),
                            constructor_input: CompiledInputSchema {
                                graph: SchemaGraph::anonymous(SchemaType::record(vec![])),
                                input_schema: InputSchema::Parameters(vec![]),
                            },
                            constructor_parameters: vec![],
                            agent_selection: golem_service_base::custom_api::AgentSelection::Key,
                        },
                        file_index: if protected {
                            vec![]
                        } else {
                            vec![RouterFileIndexEntry {
                                path: "/public/index.html".into(),
                                blob_key: AgentFileContentHash(
                                    golem_common::model::diff::Hash::from(blake3::hash(
                                        b"gol556-router-blob",
                                    )),
                                ),
                                size: 556,
                            }]
                        },
                    },
                    file_bindings: if protected {
                        vec![]
                    } else {
                        golem_schema::http::FileMapping::compile_list([("/assets/*", "/public/$1")])
                            .unwrap()
                    },
                    file_response_headers: vec![],
                }),
                security: if protected {
                    UnboundRouteSecurity::SecurityScheme(UnboundSecuritySchemeRouteSecurity {
                        security_scheme: SecuritySchemeName("deleted".into()),
                    })
                } else {
                    UnboundRouteSecurity::None
                },
                cors: CorsOptions {
                    allowed_patterns: vec![],
                },
            };
            DeploymentCompiledRouteRecord {
                environment_id: env.revision.environment_id,
                deployment_revision_id: 1,
                domain: domain.clone(),
                route_id: route.route_id,
                security_scheme: route.security_scheme().map(|s| s.0),
                compiled_route: Blob::new(route),
            }
        })
        .collect();
    repo.deploy_current(
        DeploymentRevisionCreationRecord {
            environment_id: env.revision.environment_id,
            deployment_revision_id: 1,
            version: "test".into(),
            hash: SqlBlake3Hash::empty(),
            components: vec![],
            http_api_deployments: vec![],
            mcp_deployments: vec![],
            compiled_routes: routes,
            compiled_mcp: vec![],
            registered_agent_types: vec![],
            registered_tools: vec![],
            agent_tool_bindings: vec![],
            mcp_imports: vec![],
            tool_releases: vec![],
            registered_tool_middlewares: vec![],
            tool_declaration_middleware_chains: BTreeMap::new(),
            tool_middleware_releases: vec![],
            universal_tool_middlewares: vec![],
            tool_compatibility_mode: Default::default(),
            published_tool_middlewares: vec![],
            remote_tool_middlewares: vec![],
            environment_tool_middleware_bindings: BTreeMap::new(),
            agent_tool_middleware_bindings: BTreeMap::new(),
            created_agent_secrets: vec![],
            updated_agent_secrets: vec![],
            replaced_agent_secrets: vec![],
            created_resource_definitions: vec![],
            created_retry_policies: vec![],
            user_account_id: owner.revision.account_id,
            new_tool_initial_cards: Default::default(),
        },
        false,
    )
    .await
    .unwrap()
    .signal_new_events_available(&deps.test_registry_change_notifier());
    for expected_activation in [1, 2] {
        let activation = repo
            .set_current_deployment_current(
                owner.revision.account_id,
                env.revision.environment_id,
                1,
            )
            .await
            .unwrap()
            .signal_new_events_available(&deps.test_registry_change_notifier());
        assert_eq!(activation.revision_id, expected_activation);
    }
    let records = repo
        .list_active_compiled_routes_for_domain(&domain)
        .await
        .unwrap();
    assert_eq!(records.len(), 2);
    assert!(!records[0].security_scheme_missing);
    assert!(records[1].security_scheme_missing);
    assert_eq!(
        repo.list_active_domains_for_environment(env.revision.environment_id)
            .await
            .unwrap(),
        vec![domain.clone()]
    );
    let service = DeployedRoutesService::new(repo.clone());
    let routes = service
        .get_currently_active_compiled_routes(&Domain(domain.clone()))
        .await
        .unwrap();
    assert_eq!(routes.routes.len(), 2);
    assert!(matches!(routes.routes[0].security, RouteSecurity::None));
    let RouteBehaviour::Mount(router) = &routes.routes[0].behavior else {
        panic!("expected router")
    };
    assert_eq!(
        router.file_bindings,
        vec![FileMapping::Subtree(
            golem_schema::http::SubtreeFileMapping {
                public_prefix: vec!["assets".into()],
                filesystem_root: "/public".into()
            }
        )]
    );
    let MountFileSource::Router { file_index, .. } = &router.files else {
        panic!("expected router files")
    };
    assert_eq!(file_index.len(), 1);
    assert_eq!(file_index[0].path, "/public/index.html");
    assert_eq!(file_index[0].size, 556);
    assert_eq!(
        file_index[0].blob_key,
        AgentFileContentHash(golem_common::model::diff::Hash::from(blake3::hash(
            b"gol556-router-blob"
        )))
    );
    let grpc: golem_api_grpc::proto::golem::customapi::CompiledRoutes = routes.into();
    let grpc_roundtrip: golem_service_base::custom_api::CompiledRoutes = grpc.try_into().unwrap();
    let RouteBehaviour::Mount(router) = &grpc_roundtrip.routes[0].behavior else {
        panic!("expected gRPC router")
    };
    assert_eq!(
        router.file_bindings,
        vec![FileMapping::Subtree(
            golem_schema::http::SubtreeFileMapping {
                public_prefix: vec!["assets".into()],
                filesystem_root: "/public".into()
            }
        )]
    );
    let MountFileSource::Router { file_index, .. } = &router.files else {
        panic!("expected router files")
    };
    assert_eq!(file_index.len(), 1);
    assert_eq!(file_index[0].path, "/public/index.html");
    assert_eq!(file_index[0].size, 556);
    assert_eq!(
        file_index[0].blob_key,
        AgentFileContentHash(golem_common::model::diff::Hash::from(blake3::hash(
            b"gol556-router-blob"
        )))
    );
    assert!(matches!(
        grpc_roundtrip.routes[1].security,
        RouteSecurity::Unavailable
    ));
    use golem_common::model::agent::AgentFileContentHash;
    use golem_common::model::security_scheme::{Provider, SecuritySchemeId};
    use golem_registry_service::repo::model::security_scheme::SecuritySchemeRevisionRecord;
    use golem_registry_service::repo::security_scheme::{DbSecuritySchemeRepo, SecuritySchemeRepo};
    use golem_service_base::custom_api::RouterFileIndexEntry;
    for _ in 0..2 {
        let id = SecuritySchemeId::new();
        let mut revision = SecuritySchemeRevisionRecord::creation(
            id,
            Provider::Google(golem_schema::Empty {}),
            "test".into(),
            "test".into(),
            &openidconnect::RedirectUrl::new("https://example.com/callback".into()).unwrap(),
            &[],
            &golem_common::model::security_scheme::SecuritySchemeLogin::Cookie(
                golem_schema::Empty {},
            ),
            golem_common::model::account::AccountId(owner.revision.account_id),
        );
        let epoch = repo
            .get_http_routing_epoch(env.revision.environment_id)
            .await
            .unwrap();
        schemes
            .create(
                env.revision.environment_id,
                epoch,
                "deleted".into(),
                revision.clone(),
            )
            .await
            .unwrap()
            .signal_new_events_available(&deps.test_registry_change_notifier());
        let routes = service
            .get_currently_active_compiled_routes(&Domain(domain.clone()))
            .await
            .unwrap();
        assert_eq!(routes.routes.len(), 2);
        assert!(
            matches!(&routes.routes[1].security, RouteSecurity::SecurityScheme(s) if s.security_scheme_id == id)
        );
        assert!(routes.security_schemes.contains_key(&id));
        revision.revision_id += 1;
        revision.audit.deleted = true;
        let epoch = repo
            .get_http_routing_epoch(env.revision.environment_id)
            .await
            .unwrap();
        schemes
            .delete(env.revision.environment_id, epoch, revision)
            .await
            .unwrap()
            .signal_new_events_available(&deps.test_registry_change_notifier());
        let routes = service
            .get_currently_active_compiled_routes(&Domain(domain.clone()))
            .await
            .unwrap();
        assert_eq!(routes.routes.len(), 2);
        assert!(matches!(
            routes.routes[1].security,
            RouteSecurity::Unavailable
        ));
        assert!(routes.security_schemes.is_empty());
    }

    domains
        .delete(domain_registration_id, owner.revision.account_id)
        .await
        .unwrap()
        .unwrap()
        .signal_new_events_available(&deps.test_registry_change_notifier());
    assert!(
        repo.list_active_domains_for_environment(env.revision.environment_id)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        repo.list_domains_for_deployment(env.revision.environment_id, 1)
            .await
            .unwrap(),
        vec![domain]
    );
}

pub async fn test_security_scheme_login_persistence(deps: &Deps) {
    use golem_common::model::security_scheme::{
        AuthorizationCodePkceConfig, Provider, SecuritySchemeId, SecuritySchemeLogin,
    };
    use golem_registry_service::model::security_scheme::SecurityScheme;
    use golem_registry_service::repo::model::security_scheme::SecuritySchemeRevisionRecord;
    use golem_registry_service::repo::security_scheme::{DbSecuritySchemeRepo, SecuritySchemeRepo};
    use golem_registry_service::services::registry_change_notifier::RequiresNotificationSignalExt;
    use golem_schema::Empty;
    use openidconnect::{RedirectUrl, Scope};

    let repo: Box<dyn SecuritySchemeRepo> = match &deps.test_db {
        TestDb::Sqlite(pool) => Box::new(DbSecuritySchemeRepo::logged(pool.clone())),
        TestDb::Postgres(pool) => Box::new(DbSecuritySchemeRepo::logged(pool.clone())),
    };
    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let env = deps.create_env(app.revision.application_id).await;
    let logins = [
        SecuritySchemeLogin::Cookie(Empty {}),
        SecuritySchemeLogin::AuthorizationCodePkce(AuthorizationCodePkceConfig {
            redirect_uris: vec![
                "https://app.example.test/callback".into(),
                "http://127.0.0.1:3000/callback".into(),
            ],
            origins: vec![
                "https://app.example.test".into(),
                "http://127.0.0.1:3000".into(),
            ],
        }),
    ];

    for (index, login) in logins.into_iter().enumerate() {
        let id = SecuritySchemeId::new();
        let name = format!("login-persistence-{index}");
        let revision = SecuritySchemeRevisionRecord::creation(
            id,
            Provider::Google(Empty {}),
            "client-id".into(),
            "client-secret".into(),
            &RedirectUrl::new("https://service.example.test/auth/callback".into()).unwrap(),
            &[Scope::new("openid".into())],
            &login,
            owner.revision.account_id.into(),
        );

        let epoch = deps
            .full_deployment_repo
            .get_http_routing_epoch(env.revision.environment_id)
            .await
            .unwrap();
        repo.create(env.revision.environment_id, epoch, name.clone(), revision)
            .await
            .unwrap()
            .signal_new_events_available(&deps.test_registry_change_notifier());

        let stored = repo
            .get_for_environment_and_name(env.revision.environment_id, &name)
            .await
            .unwrap()
            .expect("created security scheme should be readable");
        let stored: SecurityScheme = stored.try_into().unwrap();
        assert_eq!(stored.login, login);
    }
}

pub async fn test_http_routing_mutation_epoch_serializes_scheme_and_deployment_writes(deps: &Deps) {
    use golem_common::model::security_scheme::{Provider, SecuritySchemeId, SecuritySchemeLogin};
    use golem_registry_service::repo::model::audit::DeletableRevisionAuditFields;
    use golem_registry_service::repo::model::security_scheme::SecuritySchemeRevisionRecord;
    use golem_registry_service::repo::security_scheme::{DbSecuritySchemeRepo, SecuritySchemeRepo};
    use golem_schema::Empty;
    use openidconnect::RedirectUrl;

    let (deployment_a, security_a): (Box<dyn DeploymentRepo>, Box<dyn SecuritySchemeRepo>) =
        match &deps.test_db {
            TestDb::Sqlite(pool) => (
                Box::new(DbDeploymentRepo::new(pool.clone())),
                Box::new(DbSecuritySchemeRepo::new(pool.clone())),
            ),
            TestDb::Postgres(pool) => (
                Box::new(DbDeploymentRepo::new(pool.clone())),
                Box::new(DbSecuritySchemeRepo::new(pool.clone())),
            ),
        };
    let (deployment_b, security_b): (Box<dyn DeploymentRepo>, Box<dyn SecuritySchemeRepo>) =
        match &deps.routing_test_db {
            TestDb::Sqlite(pool) => (
                Box::new(DbDeploymentRepo::new(pool.clone())),
                Box::new(DbSecuritySchemeRepo::new(pool.clone())),
            ),
            TestDb::Postgres(pool) => (
                Box::new(DbDeploymentRepo::new(pool.clone())),
                Box::new(DbSecuritySchemeRepo::new(pool.clone())),
            ),
        };

    let owner = deps.create_account().await;
    let app = deps.create_application(owner.revision.account_id).await;
    let make_revision = |id, revision_id| {
        let mut revision = SecuritySchemeRevisionRecord::creation(
            id,
            Provider::Google(Empty {}),
            "client-id".into(),
            "client-secret".into(),
            &RedirectUrl::new("https://service.example.test/auth/callback".into()).unwrap(),
            &[],
            &SecuritySchemeLogin::Cookie(Empty {}),
            owner.revision.account_id.into(),
        );
        revision.revision_id = revision_id;
        if revision_id > 0 {
            revision.audit = DeletableRevisionAuditFields::new(owner.revision.account_id);
        }
        revision
    };

    // Deployment commits after both services validated epoch 1; the stale scheme update loses.
    let deploy_wins_env = deps.create_env(app.revision.application_id).await;
    let deploy_wins_id = SecuritySchemeId::new();
    let _ = security_a
        .create(
            deploy_wins_env.revision.environment_id,
            0,
            "auth".into(),
            make_revision(deploy_wins_id, 0),
        )
        .await
        .unwrap();
    let shared_epoch = deployment_a
        .get_http_routing_epoch(deploy_wins_env.revision.environment_id)
        .await
        .unwrap();
    let _ = deployment_a
        .deploy(
            empty_deployment_creation(
                deploy_wins_env.revision.environment_id,
                1,
                "deploy-wins",
                owner.revision.account_id,
            ),
            false,
            shared_epoch,
        )
        .await
        .unwrap();
    assert!(matches!(
        security_b
            .update(
                deploy_wins_env.revision.environment_id,
                shared_epoch,
                make_revision(deploy_wins_id, 1),
            )
            .await,
        Err(golem_registry_service::repo::model::security_scheme::SecuritySchemeRepoError::ConcurrentModification)
    ));
    assert_eq!(
        security_a
            .get_for_environment_and_name(deploy_wins_env.revision.environment_id, "auth")
            .await
            .unwrap()
            .unwrap()
            .revision
            .revision_id,
        0
    );
    assert_eq!(
        deployment_b
            .get_currently_deployed_revision(deploy_wins_env.revision.environment_id)
            .await
            .unwrap()
            .unwrap()
            .revision_id,
        1
    );

    // Scheme update commits after both services validated epoch 1; the stale deployment loses.
    let scheme_wins_env = deps.create_env(app.revision.application_id).await;
    let scheme_wins_id = SecuritySchemeId::new();
    let _ = security_a
        .create(
            scheme_wins_env.revision.environment_id,
            0,
            "auth".into(),
            make_revision(scheme_wins_id, 0),
        )
        .await
        .unwrap();
    let shared_epoch = deployment_a
        .get_http_routing_epoch(scheme_wins_env.revision.environment_id)
        .await
        .unwrap();
    let _ = security_b
        .update(
            scheme_wins_env.revision.environment_id,
            shared_epoch,
            make_revision(scheme_wins_id, 1),
        )
        .await
        .unwrap();
    assert!(matches!(
        deployment_a
            .deploy(
                empty_deployment_creation(
                    scheme_wins_env.revision.environment_id,
                    1,
                    "scheme-wins",
                    owner.revision.account_id,
                ),
                false,
                shared_epoch,
            )
            .await,
        Err(DeployRepoError::ConcurrentModification)
    ));
    assert_eq!(
        security_a
            .get_for_environment_and_name(scheme_wins_env.revision.environment_id, "auth")
            .await
            .unwrap()
            .unwrap()
            .revision
            .revision_id,
        1
    );
    assert!(
        deployment_b
            .get_currently_deployed_revision(scheme_wins_env.revision.environment_id)
            .await
            .unwrap()
            .is_none()
    );

    // Activating an older deployment uses the same guard, and a failed write rolls the claim back.
    let activation_epoch = deployment_a
        .get_http_routing_epoch(deploy_wins_env.revision.environment_id)
        .await
        .unwrap();
    let _ = deployment_a
        .deploy(
            empty_deployment_creation(
                deploy_wins_env.revision.environment_id,
                2,
                "newer",
                owner.revision.account_id,
            ),
            false,
            activation_epoch,
        )
        .await
        .unwrap();
    let stale_activation_epoch = deployment_b
        .get_http_routing_epoch(deploy_wins_env.revision.environment_id)
        .await
        .unwrap();
    let _ = security_a
        .update(
            deploy_wins_env.revision.environment_id,
            stale_activation_epoch,
            make_revision(deploy_wins_id, 1),
        )
        .await
        .unwrap();
    assert!(matches!(
        deployment_b
            .set_current_deployment(
                owner.revision.account_id,
                deploy_wins_env.revision.environment_id,
                1,
                stale_activation_epoch,
            )
            .await,
        Err(DeployRepoError::ConcurrentModification)
    ));
    assert_eq!(
        deployment_a
            .get_currently_deployed_revision(deploy_wins_env.revision.environment_id)
            .await
            .unwrap()
            .unwrap()
            .revision_id,
        2
    );

    let before_failed_write = deployment_a
        .get_http_routing_epoch(deploy_wins_env.revision.environment_id)
        .await
        .unwrap();
    let history_before_failed_write = deployment_a
        .list_deployment_history(deploy_wins_env.revision.environment_id)
        .await
        .unwrap();
    let outbox_before_failed_write = deps
        .registry_change_repo
        .get_latest_event_id()
        .await
        .unwrap();
    assert!(
        deployment_b
            .deploy(
                empty_deployment_creation(
                    deploy_wins_env.revision.environment_id,
                    2,
                    "duplicate-revision",
                    owner.revision.account_id,
                ),
                false,
                before_failed_write,
            )
            .await
            .is_err()
    );
    assert_eq!(
        deployment_a
            .get_http_routing_epoch(deploy_wins_env.revision.environment_id)
            .await
            .unwrap(),
        before_failed_write
    );
    assert_eq!(
        deployment_a
            .list_deployment_history(deploy_wins_env.revision.environment_id)
            .await
            .unwrap(),
        history_before_failed_write
    );
    assert_eq!(
        deps.registry_change_repo
            .get_latest_event_id()
            .await
            .unwrap(),
        outbox_before_failed_write
    );

    // Same-kind stale mutations also conflict, and fresh final state is internally compatible.
    let same_kind_env = deps.create_env(app.revision.application_id).await;
    let same_kind_epoch = deployment_a
        .get_http_routing_epoch(same_kind_env.revision.environment_id)
        .await
        .unwrap();
    let _ = security_a
        .create(
            same_kind_env.revision.environment_id,
            same_kind_epoch,
            "first".into(),
            make_revision(SecuritySchemeId::new(), 0),
        )
        .await
        .unwrap();
    assert!(matches!(
        security_b
            .create(
                same_kind_env.revision.environment_id,
                same_kind_epoch,
                "second".into(),
                make_revision(SecuritySchemeId::new(), 0),
            )
            .await,
        Err(golem_registry_service::repo::model::security_scheme::SecuritySchemeRepoError::ConcurrentModification)
    ));
    assert_eq!(
        security_a
            .get_for_environment(same_kind_env.revision.environment_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        deployment_b
            .list_active_domains_for_environment(same_kind_env.revision.environment_id)
            .await
            .unwrap()
            .is_empty()
    );
}

fn audit_staging_record(
    event: u128,
) -> golem_registry_service::repo::audit_staging::AuditStagingRecord {
    golem_registry_service::repo::audit_staging::AuditStagingRecord {
        event_id: Uuid::from_u128(event),
        recorded_at: golem_service_base::repo::SqlDateTime::now(),
        surface: "rest".to_string(),
        operation: "read-agent-oplog".to_string(),
        outcome: "allowed".to_string(),
        target_account_id: Some(Uuid::from_u128(0xacc0)),
        target_environment_id: Some(Uuid::from_u128(0xe0)),
        record: r#"{"version":1,"operation":"read-agent-oplog"}"#.to_string(),
    }
}

pub async fn test_audit_staging_stores_a_record_once(deps: &Deps) {
    let record = audit_staging_record(0xa1);

    deps.audit_staging_repo.insert(&record).await.unwrap();
    // A sender that lost the answer sends the same event again; the table keeps one row.
    deps.audit_staging_repo.insert(&record).await.unwrap();

    let stored = deps.audit_staging_repo.get(record.event_id).await.unwrap();
    assert!(stored == Some(record));
}

pub async fn test_audit_staging_insert_commits_with_its_transaction(deps: &Deps) {
    use golem_registry_service::repo::audit_staging::DbAuditStagingRepo;

    let rolled_back = audit_staging_record(0xa2);
    let committed = audit_staging_record(0xa3);

    match &deps.test_db {
        TestDb::Postgres(pool) => {
            let mut tx = pool
                .with_rw("audit_staging_test", "insert")
                .begin()
                .await
                .unwrap();
            DbAuditStagingRepo::<PostgresPool>::insert_in_tx(&mut tx, &rolled_back)
                .await
                .unwrap();
            tx.rollback().await.unwrap();

            let mut tx = pool
                .with_rw("audit_staging_test", "insert")
                .begin()
                .await
                .unwrap();
            DbAuditStagingRepo::<PostgresPool>::insert_in_tx(&mut tx, &committed)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        TestDb::Sqlite(pool) => {
            let mut tx = pool
                .with_rw("audit_staging_test", "insert")
                .begin()
                .await
                .unwrap();
            DbAuditStagingRepo::<SqlitePool>::insert_in_tx(&mut tx, &rolled_back)
                .await
                .unwrap();
            tx.rollback().await.unwrap();

            let mut tx = pool
                .with_rw("audit_staging_test", "insert")
                .begin()
                .await
                .unwrap();
            DbAuditStagingRepo::<SqlitePool>::insert_in_tx(&mut tx, &committed)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
    }

    assert!(
        deps.audit_staging_repo
            .get(rolled_back.event_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        deps.audit_staging_repo
            .get(committed.event_id)
            .await
            .unwrap()
            == Some(committed)
    );
}

pub async fn test_audit_staging_fills_the_target_account_from_the_environment(deps: &Deps) {
    let account = deps.create_account().await;
    let application = deps.create_application(account.revision.account_id).await;
    let environment = deps.create_env(application.revision.application_id).await;
    // An agent's record names its environment but no account.
    let mut record = audit_staging_record(0xa4);
    record.target_account_id = None;
    record.target_environment_id = Some(environment.revision.environment_id);

    deps.audit_staging_repo.insert(&record).await.unwrap();

    let stored = deps
        .audit_staging_repo
        .get(record.event_id)
        .await
        .unwrap()
        .unwrap();
    assert!(stored.target_account_id == Some(application.account_id));
    assert!(stored.target_environment_id == Some(environment.revision.environment_id));
    assert!(stored.record == record.record);
}

pub async fn test_audit_staging_keeps_the_target_account_of_the_record(deps: &Deps) {
    let account = deps.create_account().await;
    let application = deps.create_application(account.revision.account_id).await;
    let environment = deps.create_env(application.revision.application_id).await;
    let mut record = audit_staging_record(0xa5);
    record.target_environment_id = Some(environment.revision.environment_id);

    deps.audit_staging_repo.insert(&record).await.unwrap();

    let stored = deps
        .audit_staging_repo
        .get(record.event_id)
        .await
        .unwrap()
        .unwrap();
    assert!(stored.target_account_id == record.target_account_id);
}

pub async fn test_audit_staging_stores_a_record_of_an_unknown_environment_without_an_account(
    deps: &Deps,
) {
    let mut record = audit_staging_record(0xa6);
    record.target_account_id = None;
    record.target_environment_id = Some(Uuid::from_u128(0xe0e0));

    deps.audit_staging_repo.insert(&record).await.unwrap();

    let stored = deps.audit_staging_repo.get(record.event_id).await.unwrap();
    assert!(stored == Some(record));
}

pub async fn test_audit_staging_keeps_the_record_of_a_decision(deps: &Deps) {
    use golem_common::model::AgentFingerprint;
    use golem_common::model::auth::TokenId;
    use golem_common::model::authority::{
        AgentTarget, AuthorizationRequest, CatalogOperation, Decision, Grantors, Operation,
        Resource, Target,
    };
    use golem_common::model::caller::{AccountAuthentication, AccountPrincipal, Caller, Principal};
    use golem_registry_service::repo::audit_staging::AuditStagingRecord;
    use golem_service_base::model::auth::audit::{AuditContext, AuditRecord};
    use golem_service_base::model::auth::surface::Surface;

    let environment_id = EnvironmentId(Uuid::from_u128(0xe7));
    let request = AuthorizationRequest::new(
        Caller::entry(Principal::Account(AccountPrincipal {
            issuer: "https://golem.example".to_string(),
            account_id: AccountId(Uuid::from_u128(0xa7)),
            authentication: AccountAuthentication::ApiToken,
        })),
        Operation::single(
            CatalogOperation::ReadAgentOplog,
            Resource::None,
            Target::Agent(AgentTarget {
                environment_id,
                agent_type: AgentTypeName("Report".to_string()),
                agent_id: AgentId::from_parts(7, 0x71),
                fingerprint: Some(AgentFingerprint(Uuid::from_u128(0xf7))),
            }),
        )
        .unwrap(),
    );
    let record = AuditRecord::new(
        &request,
        &Decision::Allow(Grantors::default()),
        &AuditContext::new(Surface::Rest).authenticated_by(TokenId(Uuid::from_u128(0x70))),
    );

    let row = AuditStagingRecord::from_audit_record(&record).unwrap();
    assert!(row.event_id == record.event_id);
    assert!(row.outcome == "allowed");
    assert!(row.operation == "read-agent-oplog");
    assert!(row.surface == "rest");
    assert!(row.target_environment_id == Some(environment_id.0));
    assert!(row.target_account_id == None);

    deps.audit_staging_repo.insert(&row).await.unwrap();
    let stored = deps
        .audit_staging_repo
        .get(record.event_id)
        .await
        .unwrap()
        .unwrap();
    assert!(stored.to_audit_record().unwrap() == record);
}

/// Token values computed outside this code base from the token form: the 43 base62 digits of a
/// 256-bit number, the 6 base62 digits of the CRC32 of those digits, and the SHA-256 of the whole
/// value.
const CARD_TOKEN_VECTORS: [(&str, &str); 4] = [
    (
        "golem_ct_00000000000000000000000000000000000000000002CZclj",
        "b344d6da40ae68fa8ffa0473d3d27518871f196b00033af0cb778d397bf2cc8b",
    ),
    (
        "golem_ct_00000000000000000000000000000000000000000010HNUPx",
        "1be89e4b81f0491fcff55a2ead631ee3d90f07415817994ffa893aeef41d5c20",
    ),
    (
        "golem_ct_yhjskwdA6OZ1AL1YmHWZWm8LLG7HjnuCA2j5rOw8Xp13sRzl1",
        "b1d85d47d9f2cf8cf731c27f16fcef2790c3f2aad0e42ed6e927b5a7f41db6de",
    ),
    (
        "golem_ct_003aUlTJC7tjlCTQj2uNU3MFagCXG9LRKRcwGkBIDlf1Yo7hP",
        "65e4015c9c95347ab42e676d6eeee2274511ec6a0c699b7edbe6d15458d78958",
    ),
];

/// A value in the token form that no test stores.
const ABSENT_CARD_TOKEN: &str = "golem_ct_ehv1hsdOHPxDuX3xn9YyIKbgl4yJuySCWzdimD4heup3lAlsO";

/// A '-' in the random part, with the CRC32 of those 43 characters.
const NON_ALPHABET_CARD_TOKEN: &str = "golem_ct_000000000000000000000000000000000000000000-0V0SnO";

/// 2^256 with a correct checksum: one more than the largest random part.
const OVERFLOWING_CARD_TOKEN: &str = "golem_ct_yhjskwdA6OZ1AL1YmHWZWm8LLG7HjnuCA2j5rOw8Xp21MwCft";

fn card_token_repo(deps: &Deps) -> Arc<dyn CardTokenRepo> {
    match &deps.test_db {
        TestDb::Postgres(pool) => Arc::new(DbCardTokenRepo::logged(pool.clone())),
        TestDb::Sqlite(pool) => Arc::new(DbCardTokenRepo::logged(pool.clone())),
    }
}

fn card_token_service(repo: Arc<dyn CardTokenRepo>) -> CardTokenService {
    CardTokenService::new(repo, Arc::new(NoopCardTokenRecoveryLog))
}

fn token_card_v2() -> v2::Card {
    v2::Card {
        token_permission: true,
        ..stored_card_v2(Vec::new())
    }
}

fn millis_from_now(delta: i64) -> GolemTimestamp {
    GolemTimestamp::from((GolemTimestamp::now_utc().to_millis() as i64 + delta) as u64)
}

fn sha256_of(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

type CardTokenRow = (Vec<u8>, Vec<u8>, String, Option<String>, Option<Vec<u8>>);

async fn card_token_row(deps: &Deps, id: CardTokenId) -> CardTokenRow {
    let query = "SELECT value_hash, source_networks, card_id, maker, session FROM card_tokens WHERE token_id = $1";
    match &deps.test_db {
        TestDb::Postgres(pool) => pool
            .with_ro("test", "card_token_row")
            .fetch_one_as(sqlx::query_as(query).bind(id.0))
            .await
            .unwrap(),
        TestDb::Sqlite(pool) => pool
            .with_ro("test", "card_token_row")
            .fetch_one_as(sqlx::query_as(query).bind(id.0))
            .await
            .unwrap(),
    }
}

async fn card_token_lent_child_is_null(deps: &Deps, id: CardTokenId) -> bool {
    let query = "SELECT lent_child IS NULL FROM card_tokens WHERE token_id = $1";
    match &deps.test_db {
        TestDb::Postgres(pool) => {
            let (null,): (bool,) = pool
                .with_ro("test", "card_token_lent_child_is_null")
                .fetch_one_as(sqlx::query_as(query).bind(id.0))
                .await
                .unwrap();
            null
        }
        TestDb::Sqlite(pool) => {
            let (null,): (bool,) = pool
                .with_ro("test", "card_token_lent_child_is_null")
                .fetch_one_as(sqlx::query_as(query).bind(id.0))
                .await
                .unwrap();
            null
        }
    }
}

async fn clear_card_token_lent_child(deps: &Deps, id: CardTokenId) {
    let query = "UPDATE card_tokens SET lent_child = NULL WHERE token_id = $1";
    let updated = match &deps.test_db {
        TestDb::Postgres(pool) => pool
            .with_rw("test", "clear_card_token_lent_child")
            .execute(sqlx::query(query).bind(id.0))
            .await
            .unwrap()
            .rows_affected(),
        TestDb::Sqlite(pool) => pool
            .with_rw("test", "clear_card_token_lent_child")
            .execute(sqlx::query(query).bind(id.0))
            .await
            .unwrap()
            .rows_affected(),
    };
    assert_eq!(updated, 1);
}

fn invocation_v2() -> v2::InvocationRef {
    let (agent_id, fingerprint) = agent_v2();
    v2::InvocationRef::Agent {
        agent_id,
        fingerprint,
        invocation_id: InvocationId(Uuid::new_v4()),
    }
}

/// A lent child whose grants, exceptions, conditions, bounds and confinement differ from the
/// defaults of the other test cards.
fn lent_child_v2(lender: &v2::Card, invocation: &v2::InvocationRef, ordinal: u32) -> v2::Card {
    v2::Card {
        id: v2::CardId::Lent {
            invocation: invocation.clone(),
            ordinal,
        },
        ancestors: lender
            .ancestors
            .iter()
            .cloned()
            .chain([lender.id.clone()])
            .collect(),
        grants: vec!["filesystem(?agent) @ * : write : /data/**".parse().unwrap()],
        except: vec![
            "filesystem(?agent) @ * : write : /data/secret/**"
                .parse()
                .unwrap(),
        ],
        conditions: vec![v2::Condition::SourceNetworks(vec![
            "192.168.0.0/16".parse().unwrap(),
        ])],
        bounds: vec![
            v2::Bound::Time(millis_from_now(3_600_000)),
            v2::Bound::Invocation(invocation.clone()),
        ],
        token_permission: true,
        confinement: Some(invocation.clone()),
        revoked_at: None,
    }
}

/// A directory that knows no account, environment, agent or entity. A derivation that keeps its
/// source's grants needs no fact from it.
struct NoDirectory;

impl v2::Directory for NoDirectory {
    fn golem_issuer(&self) -> &str {
        ""
    }

    fn account_path(&self, _: &AccountId) -> Option<AccountPath> {
        None
    }

    fn environment(&self, _: &EnvironmentId) -> Option<v2::EnvironmentPlace> {
        None
    }

    fn agent(&self, _: &AgentId) -> Option<v2::AgentPlace> {
        None
    }

    fn entity_owner(&self, _: Class, _: &EntityIdText) -> Option<v2::EntityOwner> {
        None
    }
}

/// Counts the reads that reach the store.
struct CountingCardTokenRepo {
    inner: Arc<dyn CardTokenRepo>,
    reads: Arc<AtomicUsize>,
}

#[async_trait]
impl CardTokenRepo for CountingCardTokenRepo {
    async fn insert(&self, record: &CardTokenRecord) -> Result<(), CardTokenRepoError> {
        self.inner.insert(record).await
    }

    async fn get(&self, id: CardTokenId) -> RepoResult<Option<CardTokenRecord>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get(id).await
    }

    async fn get_by_value_hash(
        &self,
        value_hash: &[u8; 32],
    ) -> RepoResult<Option<CardTokenRecord>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_by_value_hash(value_hash).await
    }

    async fn list_by_card(&self, card: &v2::CardId) -> RepoResult<Vec<CardTokenMetadata>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.list_by_card(card).await
    }

    async fn revoke(&self, id: CardTokenId, revoked_at: &SqlDateTime) -> RepoResult<bool> {
        self.inner.revoke(id, revoked_at).await
    }
}

/// A recovery log that can refuse its writes. Each write notes whether the token was still live
/// in the store while the write was pending.
struct FakeCardTokenRecoveryLog {
    repo: Arc<dyn CardTokenRepo>,
    fail: AtomicBool,
    records: std::sync::Mutex<Vec<(CardTokenId, GolemTimestamp, bool)>>,
}

#[async_trait]
impl CardTokenRecoveryLog for FakeCardTokenRecoveryLog {
    async fn record_revocation(
        &self,
        id: CardTokenId,
        revoked_at: GolemTimestamp,
    ) -> Result<(), anyhow::Error> {
        let live = self
            .repo
            .get(id)
            .await
            .unwrap()
            .is_some_and(|record| record.token().revoked_at.is_none());
        self.records.lock().unwrap().push((id, revoked_at, live));
        if self.fail.load(Ordering::SeqCst) {
            Err(anyhow::anyhow!("the recovery log is unavailable"))
        } else {
            Ok(())
        }
    }
}

pub async fn test_card_token_hash_only_and_metadata_listing(deps: &Deps) {
    let service = card_token_service(card_token_repo(deps));
    let card = token_card_v2();
    let other_card = token_card_v2();
    let first = service
        .create(
            &card,
            Some(Pair::new("https://login.acme.example", "a\0b")),
            CardTokenOptions {
                expires_at: Some(
                    GolemTimestamp::from_str("2999-01-01T00:00:00.123456789Z").unwrap(),
                ),
                source_networks: vec!["10.0.0.0/8".parse().unwrap()],
                session: Some(SessionRef("s\0t".to_string())),
            },
        )
        .await
        .unwrap();
    let second = service
        .create(&card, None, CardTokenOptions::default())
        .await
        .unwrap();
    let other = service
        .create(&other_card, None, CardTokenOptions::default())
        .await
        .unwrap();
    assert!(first.value.value() != second.value.value());

    for created in [&first, &second, &other] {
        let value = created.value.value();
        let random_part = &value.as_bytes()["golem_ct_".len()..][..43];
        let (hash, networks, card_id, maker, session) =
            card_token_row(deps, created.metadata.id).await;
        assert_eq!(hash, sha256_of(value).to_vec());
        for column in [
            networks,
            card_id.into_bytes(),
            maker.unwrap_or_default().into_bytes(),
            session.unwrap_or_default(),
        ] {
            assert!(
                !column.windows(random_part.len()).any(|w| w == random_part),
                "a column holds the token value"
            );
        }
        let resolved = service.resolve(&created.value).await.unwrap().unwrap();
        assert_eq!(resolved.token().id, created.metadata.id);
        assert_eq!(resolved.token().value_hash, sha256_of(value));
    }

    assert_eq!(
        first.metadata.expires_at,
        Some(GolemTimestamp::from_str("2999-01-01T00:00:00.123Z").unwrap())
    );
    let mut expected = vec![first.metadata.clone(), second.metadata.clone()];
    for _ in 0..6 {
        expected.push(
            service
                .create(&card, None, CardTokenOptions::default())
                .await
                .unwrap()
                .metadata,
        );
    }
    expected.sort_by_key(|metadata| metadata.id);
    assert_eq!(service.list_by_card(&card.id).await.unwrap(), expected);
    assert_eq!(
        service.list_by_card(&other_card.id).await.unwrap(),
        vec![other.metadata.clone()]
    );
    assert_eq!(
        service.list_by_card(&token_card_v2().id).await.unwrap(),
        Vec::new()
    );
}

pub async fn test_card_token_format_and_checksum(deps: &Deps) {
    let repo = card_token_repo(deps);
    let service = card_token_service(repo.clone());
    let card = token_card_v2();

    for _ in 0..3 {
        let created = service
            .create(&card, None, CardTokenOptions::default())
            .await
            .unwrap();
        let value = created.value.value();
        assert_eq!(value.len(), 58, "{value}");
        let digits = value.strip_prefix("golem_ct_").unwrap();
        assert!(digits.bytes().all(|b| b.is_ascii_alphanumeric()), "{value}");
        let resolved = service.resolve(&created.value).await.unwrap().unwrap();
        assert_eq!(resolved.token().id, created.metadata.id);
    }

    for (value, hash_hex) in CARD_TOKEN_VECTORS {
        let value_hash: [u8; 32] = hex::decode(hash_hex).unwrap().try_into().unwrap();
        let token = v2::Token {
            id: CardTokenId(Uuid::new_v4()),
            value_hash,
            card: card.id.clone(),
            maker: None,
            expires_at: None,
            source_networks: Vec::new(),
            session: None,
            revoked_at: None,
        };
        match repo
            .insert(&CardTokenRecord::new(token, None).unwrap())
            .await
        {
            Ok(()) | Err(CardTokenRepoError::TokenAlreadyExists(_)) => {}
            Err(error) => panic!("{error}"),
        }
        let resolved = service.resolve(&PresentedToken::new(value)).await.unwrap();
        assert_eq!(
            resolved.map(|record| record.token().value_hash),
            Some(value_hash),
            "{value}"
        );
    }
}

pub async fn test_card_token_malformed_values_do_not_read(deps: &Deps) {
    let reads = Arc::new(AtomicUsize::new(0));
    let service = card_token_service(Arc::new(CountingCardTokenRepo {
        inner: card_token_repo(deps),
        reads: reads.clone(),
    }));
    let valid = ABSENT_CARD_TOKEN;
    let last = if valid.ends_with('O') { 'P' } else { 'O' };
    let malformed = vec![
        String::new(),
        valid.replacen("golem_ct_", "golem_cx_", 1),
        valid[..57].to_string(),
        format!("{valid}0"),
        format!(" {valid}"),
        format!("{valid} "),
        format!("{}\u{e9}{}", &valid[..20], &valid[22..]),
        format!("{}-{}", &valid[..20], &valid[21..]),
        format!("{}{last}", &valid[..57]),
        OVERFLOWING_CARD_TOKEN.to_string(),
        NON_ALPHABET_CARD_TOKEN.to_string(),
    ];
    for value in malformed {
        assert!(
            service
                .resolve(&PresentedToken::new(value.clone()))
                .await
                .unwrap()
                .is_none(),
            "{value}"
        );
    }
    assert_eq!(reads.load(Ordering::SeqCst), 0);

    assert!(
        service
            .resolve(&PresentedToken::new(valid))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(reads.load(Ordering::SeqCst), 1);
}

pub async fn test_card_token_unique_hash_and_id(deps: &Deps) {
    let repo = card_token_repo(deps);
    let service = card_token_service(repo.clone());
    let card = token_card_v2();
    let first = service
        .create(&card, None, CardTokenOptions::default())
        .await
        .unwrap();
    let second = service
        .create(&card, None, CardTokenOptions::default())
        .await
        .unwrap();
    let first_token = repo.get(first.metadata.id).await.unwrap().unwrap();
    let second_token = repo.get(second.metadata.id).await.unwrap().unwrap();

    let same_hash = v2::Token {
        id: CardTokenId(Uuid::new_v4()),
        card: token_card_v2().id,
        ..first_token.token().clone()
    };
    assert!(matches!(
        repo.insert(&CardTokenRecord::new(same_hash, None).unwrap())
            .await,
        Err(CardTokenRepoError::TokenAlreadyExists(_))
    ));
    let same_id = v2::Token {
        value_hash: sha256_of(&Uuid::new_v4().to_string()),
        card: token_card_v2().id,
        ..second_token.token().clone()
    };
    assert!(matches!(
        repo.insert(&CardTokenRecord::new(same_id.clone(), None).unwrap())
            .await,
        Err(CardTokenRepoError::TokenAlreadyExists(_))
    ));

    assert_eq!(
        service.resolve(&first.value).await.unwrap(),
        Some(first_token)
    );
    assert_eq!(
        repo.get(second.metadata.id).await.unwrap(),
        Some(second_token)
    );
    assert_eq!(
        repo.get_by_value_hash(&same_id.value_hash).await.unwrap(),
        None
    );
}

pub async fn test_card_token_creation_rejects_invalid_card_or_expiry(deps: &Deps) {
    let service = card_token_service(card_token_repo(deps));
    let refusals = [
        (stored_card_v2(Vec::new()), None),
        (
            v2::Card {
                revoked_at: Some(millis_from_now(-1_000)),
                ..token_card_v2()
            },
            None,
        ),
        (
            v2::Card {
                bounds: vec![v2::Bound::SelfBound],
                ..token_card_v2()
            },
            None,
        ),
        (
            v2::Card {
                bounds: vec![
                    v2::Bound::Time(millis_from_now(3_600_000)),
                    v2::Bound::Time(millis_from_now(-1_000)),
                ],
                ..token_card_v2()
            },
            None,
        ),
    ];
    let mut errors = Vec::new();
    for (card, expires_at) in &refusals {
        let error = service
            .create(
                card,
                None,
                CardTokenOptions {
                    expires_at: *expires_at,
                    ..CardTokenOptions::default()
                },
            )
            .await
            .unwrap_err();
        errors.push(error.to_string());
        assert_eq!(service.list_by_card(&card.id).await.unwrap(), Vec::new());
    }
    assert!(matches!(
        errors.as_slice(),
        [a, b, c, d] if a.contains("token permission")
            && b.contains("revoked")
            && c.contains("self bound")
            && d.contains("ended")
    ));

    let end = millis_from_now(3_600_000);
    let bounded = v2::Card {
        bounds: vec![
            v2::Bound::Time(millis_from_now(7_200_000)),
            v2::Bound::Time(end),
            v2::Bound::Time(millis_from_now(10_800_000)),
        ],
        ..token_card_v2()
    };
    for expires_at in [
        GolemTimestamp::from(end.to_millis() + 1),
        millis_from_now(-1_000),
        GolemTimestamp::from_str("1969-12-31T23:59:59Z").unwrap(),
    ] {
        assert!(matches!(
            service
                .create(
                    &bounded,
                    None,
                    CardTokenOptions {
                        expires_at: Some(expires_at),
                        ..CardTokenOptions::default()
                    },
                )
                .await,
            Err(CardTokenError::InvalidExpiry)
        ));
    }
    assert_eq!(service.list_by_card(&bounded.id).await.unwrap(), Vec::new());

    let unbounded = token_card_v2();
    assert!(matches!(
        service
            .create(
                &unbounded,
                None,
                CardTokenOptions {
                    expires_at: Some(GolemTimestamp::from_str("9999-12-31T00:00:00Z").unwrap()),
                    ..CardTokenOptions::default()
                },
            )
            .await,
        Err(CardTokenError::InvalidExpiry)
    ));
    assert_eq!(
        service.list_by_card(&unbounded.id).await.unwrap(),
        Vec::new()
    );

    let at_end = service
        .create(
            &bounded,
            None,
            CardTokenOptions {
                expires_at: Some(end),
                ..CardTokenOptions::default()
            },
        )
        .await
        .unwrap();
    let without_expiry = service
        .create(&bounded, None, CardTokenOptions::default())
        .await
        .unwrap();
    assert_eq!(at_end.metadata.expires_at, Some(end));
    assert_eq!(without_expiry.metadata.expires_at, None);
    assert_eq!(service.list_by_card(&bounded.id).await.unwrap().len(), 2);
}

pub async fn test_card_token_revoke_preserves_card_and_first_time(deps: &Deps) {
    let repo = card_token_repo(deps);
    let service = card_token_service(repo.clone());
    let (store, _) = card_store_v2(deps);
    let card = token_card_v2();
    store.store(card.clone()).await.unwrap();
    let first = service
        .create(&card, None, CardTokenOptions::default())
        .await
        .unwrap();
    let second = service
        .create(&card, None, CardTokenOptions::default())
        .await
        .unwrap();

    assert!(service.revoke(first.metadata.id).await.unwrap());
    let revoked_at = repo
        .get(first.metadata.id)
        .await
        .unwrap()
        .unwrap()
        .token()
        .revoked_at;
    assert!(revoked_at.is_some());

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(!service.revoke(first.metadata.id).await.unwrap());
    assert!(
        !repo
            .revoke(first.metadata.id, &SqlDateTime::now())
            .await
            .unwrap()
    );
    assert!(!service.revoke(CardTokenId(Uuid::new_v4())).await.unwrap());

    let resolved = service.resolve(&first.value).await.unwrap().unwrap();
    assert_eq!(resolved.token().revoked_at, revoked_at);
    assert_eq!(
        repo.get(second.metadata.id)
            .await
            .unwrap()
            .unwrap()
            .token()
            .revoked_at,
        None
    );
    assert_eq!(service.list_by_card(&card.id).await.unwrap().len(), 2);
    assert_eq!(store.get(&card.id).await.unwrap(), Some(card.clone()));
    assert!(!store.is_revoked(&card).await.unwrap());
}

pub async fn test_card_token_recovery_failure_prevents_revoke(deps: &Deps) {
    let repo = card_token_repo(deps);
    let recovery = Arc::new(FakeCardTokenRecoveryLog {
        repo: repo.clone(),
        fail: AtomicBool::new(true),
        records: std::sync::Mutex::new(Vec::new()),
    });
    let service = CardTokenService::new(repo.clone(), recovery.clone());
    let created = service
        .create(&token_card_v2(), None, CardTokenOptions::default())
        .await
        .unwrap();
    let id = created.metadata.id;

    assert!(matches!(
        service.revoke(id).await,
        Err(CardTokenError::RecoveryRecord(_))
    ));
    assert_eq!(
        service
            .resolve(&created.value)
            .await
            .unwrap()
            .unwrap()
            .token()
            .revoked_at,
        None
    );

    recovery.fail.store(false, Ordering::SeqCst);
    assert!(service.revoke(id).await.unwrap());
    let records = recovery.records.lock().unwrap().clone();
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|(record_id, _, live)| *record_id == id && *live)
    );
    assert_eq!(
        repo.get(id).await.unwrap().unwrap().token().revoked_at,
        Some(records[1].1)
    );

    assert!(!service.revoke(id).await.unwrap());
    assert_eq!(recovery.records.lock().unwrap().len(), 2);
}

pub async fn test_card_token_keeps_typed_card_ids(deps: &Deps) {
    let service = card_token_service(card_token_repo(deps));
    let issuer = GolemIssuer::generate();
    let (agent_id, fingerprint) = agent_v2();
    let invocation = invocation_v2();
    let confined = v2::Card {
        ancestors: vec![v2::CardId::Stored(Uuid::new_v4())],
        bounds: vec![v2::Bound::Invocation(invocation.clone())],
        confinement: Some(invocation),
        ..token_card_v2()
    };
    let initial = v2::CardId::Initial {
        holder: tool_pair(&issuer),
        declared_by: v2::TypeOrTool::Tool {
            environment_id: EnvironmentId(Uuid::new_v4()),
            tool_name: ToolName::try_from("pdf").unwrap(),
        },
    };
    let narrowing = v2::CardId::Narrowing {
        agent_id,
        fingerprint,
        entry: OplogIndex::from_u64(9),
    };
    for card in [
        confined,
        v2::Card {
            id: initial,
            ..token_card_v2()
        },
        v2::Card {
            id: narrowing,
            ..token_card_v2()
        },
    ] {
        let card_id = card.id.clone();
        let created = service
            .create(&card, None, CardTokenOptions::default())
            .await
            .unwrap();
        let resolved = service.resolve(&created.value).await.unwrap().unwrap();
        assert_eq!(resolved.token().card, card_id);
        assert_eq!(resolved.lent_child(), None);
        assert!(card_token_lent_child_is_null(deps, created.metadata.id).await);
        assert_eq!(
            service.list_by_card(&card_id).await.unwrap(),
            vec![created.metadata]
        );
    }
}

pub async fn test_card_token_accepts_initial_cards_of_any_size(deps: &Deps) {
    let service = card_token_service(card_token_repo(deps));
    // Random text, so that no backend can compress it below its index entry limit.
    let long = |prefix: &str| {
        let mut text = prefix.to_string();
        for _ in 0..250 {
            text.push_str(&Uuid::new_v4().to_string());
        }
        text
    };
    let holder = Pair::new(long("https://login."), long(""));
    let neighbour = Pair::new(holder.issuer.clone(), format!("{}-", holder.subject));
    let declared_by = v2::TypeOrTool::Tool {
        environment_id: EnvironmentId(Uuid::new_v4()),
        tool_name: ToolName::try_from("pdf").unwrap(),
    };
    let initial = v2::CardId::Initial {
        holder: holder.clone(),
        declared_by: declared_by.clone(),
    };
    let other_initial = v2::CardId::Initial {
        holder: neighbour,
        declared_by,
    };
    let card = v2::Card {
        id: initial.clone(),
        ..token_card_v2()
    };
    let created = service
        .create(&card, None, CardTokenOptions::default())
        .await
        .unwrap();
    assert_eq!(
        service
            .resolve(&created.value)
            .await
            .unwrap()
            .unwrap()
            .token()
            .card,
        initial
    );
    assert_eq!(
        service.list_by_card(&initial).await.unwrap(),
        vec![created.metadata]
    );
    assert_eq!(
        service.list_by_card(&other_initial).await.unwrap(),
        Vec::new()
    );
}

pub async fn test_card_token_lent_child_copy_and_ancestors(deps: &Deps) {
    let repo = card_token_repo(deps);
    let service = card_token_service(repo.clone());
    let (store, _) = card_store_v2(deps);
    let root = token_card_v2();
    let lender = v2::Card {
        token_permission: true,
        ..derived_card_v2(&[&root])
    };
    store.store(root.clone()).await.unwrap();
    store.store(lender.clone()).await.unwrap();
    let invocation = invocation_v2();
    let derived = root
        .derive(
            v2::Derivation {
                grants: root.grants.clone(),
                expires_in: Some(std::time::Duration::from_secs(3_600)),
                ..v2::Derivation::default()
            },
            v2::CardId::Stored(Uuid::new_v4()),
            "2030-01-02T02:04:05.006789Z".parse().unwrap(),
            &NoDirectory,
        )
        .unwrap();
    let mut child = lent_child_v2(&lender, &invocation, 3);
    child.bounds.extend(derived.bounds);
    assert_eq!(child.ancestors, vec![root.id.clone(), lender.id.clone()]);

    let created = service
        .create(&child, None, CardTokenOptions::default())
        .await
        .unwrap();
    let id = created.metadata.id;
    let resolved = service.resolve(&created.value).await.unwrap().unwrap();
    assert_eq!(resolved.token().card, child.id);
    assert_eq!(resolved.lent_child(), Some(&child));
    assert!(!card_token_lent_child_is_null(deps, created.metadata.id).await);
    assert_eq!(
        repo.get(created.metadata.id).await.unwrap(),
        Some(resolved.clone())
    );
    assert_eq!(
        service.list_by_card(&child.id).await.unwrap(),
        vec![created.metadata]
    );
    assert!(matches!(
        store.get(&child.id).await,
        Err(CardStoreError::Store(CardStoreRepoError::NotStored(_)))
    ));

    let copy = resolved.lent_child().unwrap();
    assert!(!store.is_revoked(copy).await.unwrap());
    assert!(store.revoke(&root.id).await.unwrap());
    assert!(store.is_revoked(copy).await.unwrap());

    let token = resolved.token().clone();
    let sibling = lent_child_v2(&lender, &invocation, 4);
    let elsewhere = v2::Card {
        confinement: Some(invocation_v2()),
        ..child.clone()
    };
    let refusals = [
        (token.clone(), None),
        (token.clone(), Some(sibling)),
        (token.clone(), Some(elsewhere.clone())),
        (
            token.clone(),
            Some(v2::Card {
                confinement: None,
                ..child.clone()
            }),
        ),
        (
            token.clone(),
            Some(v2::Card {
                bounds: vec![v2::Bound::Invocation(invocation_v2())],
                ..child.clone()
            }),
        ),
        (
            v2::Token {
                card: lender.id.clone(),
                ..token.clone()
            },
            Some(child.clone()),
        ),
    ];
    for (token, lent_child) in refusals {
        assert!(matches!(
            CardTokenRecord::new(token, lent_child),
            Err(CardTokenRepoError::InvalidLentChild(..))
        ));
    }

    assert!(matches!(
        service
            .create(&elsewhere, None, CardTokenOptions::default())
            .await,
        Err(CardTokenError::Store(CardTokenRepoError::InvalidLentChild(
            ..
        )))
    ));
    assert_eq!(service.list_by_card(&child.id).await.unwrap().len(), 1);

    let mut precise = lent_child_v2(&lender, &invocation, 5);
    precise.bounds.push(v2::Bound::Time(
        "2090-01-02T03:04:05.006789Z".parse().unwrap(),
    ));
    assert!(matches!(
        service
            .create(&precise, None, CardTokenOptions::default())
            .await,
        Err(CardTokenError::TimeBoundPrecision)
    ));
    assert_eq!(service.list_by_card(&precise.id).await.unwrap(), Vec::new());
    assert!(matches!(
        CardTokenRecord::new(
            v2::Token {
                card: precise.id.clone(),
                ..token.clone()
            },
            Some(precise.clone()),
        ),
        Err(CardTokenRepoError::InvalidLentChild(..))
    ));

    clear_card_token_lent_child(deps, id).await;
    assert!(repo.get(id).await.is_err());
    assert!(service.resolve(&created.value).await.is_err());
}

pub async fn test_card_token_final_outcome_ends_only_child_tokens(deps: &Deps) {
    let repo = card_token_repo(deps);
    let recovery = Arc::new(FakeCardTokenRecoveryLog {
        repo: repo.clone(),
        fail: AtomicBool::new(true),
        records: std::sync::Mutex::new(Vec::new()),
    });
    let service = CardTokenService::new(repo.clone(), recovery.clone());
    let lender = token_card_v2();
    let child = lent_child_v2(&lender, &invocation_v2(), 0);
    let other = lent_child_v2(&lender, &invocation_v2(), 0);
    let mut tokens = Vec::new();
    for card in [&child, &child, &child, &other] {
        tokens.push(
            service
                .create(card, None, CardTokenOptions::default())
                .await
                .unwrap()
                .metadata
                .id,
        );
    }
    let revoked_at = |id| {
        let repo = repo.clone();
        async move { repo.get(id).await.unwrap().unwrap().token().revoked_at }
    };
    let at = GolemTimestamp::from_str("2026-01-02T03:04:05.006007008Z").unwrap();
    let stored_at = GolemTimestamp::from_str("2026-01-02T03:04:05.006Z").unwrap();

    assert!(matches!(
        service.end_lent_child(&lender.id, at).await,
        Err(CardTokenError::NotLentChild)
    ));
    for unstorable in ["1969-12-31T23:59:59Z", "9999-12-31T00:00:00Z"] {
        assert!(matches!(
            service
                .end_lent_child(&child.id, GolemTimestamp::from_str(unstorable).unwrap())
                .await,
            Err(CardTokenError::InvalidRevocationTime)
        ));
    }
    assert!(recovery.records.lock().unwrap().is_empty());
    assert!(matches!(
        service.end_lent_child(&child.id, at).await,
        Err(CardTokenError::RecoveryRecord(_))
    ));
    for id in &tokens {
        assert_eq!(revoked_at(*id).await, None);
    }

    recovery.fail.store(false, Ordering::SeqCst);
    assert!(service.revoke(tokens[1]).await.unwrap());
    let first_revocation = revoked_at(tokens[1]).await;
    assert!(first_revocation.is_some_and(|first| first != stored_at));

    assert_eq!(service.end_lent_child(&child.id, at).await.unwrap(), 2);
    assert_eq!(revoked_at(tokens[0]).await, Some(stored_at));
    assert_eq!(revoked_at(tokens[1]).await, first_revocation);
    assert_eq!(revoked_at(tokens[2]).await, Some(stored_at));
    assert_eq!(revoked_at(tokens[3]).await, None);

    let records = recovery.records.lock().unwrap().len();
    assert_eq!(service.end_lent_child(&child.id, at).await.unwrap(), 0);
    assert_eq!(service.end_lent_child(&other.id, at).await.unwrap(), 1);
    assert_eq!(revoked_at(tokens[3]).await, Some(stored_at));
    let recorded = recovery.records.lock().unwrap().clone();
    assert_eq!(recorded.len(), records + 1);
    assert!(
        recorded
            .iter()
            .filter(|(id, _, _)| *id != tokens[1])
            .all(|(_, time, live)| *time == stored_at && *live)
    );
}
