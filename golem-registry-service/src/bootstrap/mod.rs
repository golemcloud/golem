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

pub mod login;

use self::login::LoginSystem;
use crate::config::RegistryServiceConfig;
use crate::repo::account::{AccountRepo, DbAccountRepo};
use crate::repo::account_resource_override::{
    AccountResourceOverrideRepo, DbAccountResourceOverrideRepo,
};
use crate::repo::account_usage::{AccountUsageRepo, DbAccountUsageRepo};
use crate::repo::agent_secret::{AgentSecretRepo, DbAgentSecretRepo};
use crate::repo::application::{ApplicationRepo, DbApplicationRepo};
use crate::repo::audit_staging::{AuditStagingRepo, DbAuditStagingRepo};
use crate::repo::card::{CardRepo, DbCardRepo};
use crate::repo::card_store::{CardStoreRepo, DbCardStoreRepo};
use crate::repo::card_token::{CardTokenRepo, DbCardTokenRepo};
use crate::repo::component::{ComponentRepo, DbComponentRepo};
use crate::repo::deployment::{DbDeploymentRepo, DeploymentRepo};
use crate::repo::domain_registration::{DbDomainRegistrationRepo, DomainRegistrationRepo};
use crate::repo::environment::{DbEnvironmentRepo, EnvironmentRepo};
use crate::repo::environment_plugin_grant::{
    DbEnvironmentPluginGrantRepo, EnvironmentPluginGrantRepo,
};
use crate::repo::environment_tool_grant::{DbEnvironmentToolGrantRepo, EnvironmentToolGrantRepo};
use crate::repo::environment_tool_middleware_grant::{
    DbEnvironmentToolMiddlewareGrantRepo, EnvironmentToolMiddlewareGrantRepo,
};
use crate::repo::http_api_deployment::{DbHttpApiDeploymentRepo, HttpApiDeploymentRepo};
use crate::repo::installation::{DbInstallationRepo, InstallationRepo};
use crate::repo::limit::{DbLimitRepo, LimitRepo};
use crate::repo::mcp_deployment::{DbMcpDeploymentRepo, McpDeploymentRepo};
use crate::repo::mcp_oauth::{DbMcpOAuthGrantRepo, McpOAuthGrantRepo};
use crate::repo::oauth2_token::{DbOAuth2TokenRepo, OAuth2TokenRepo};
use crate::repo::oauth2_webflow_state::{DbOAuth2WebflowStateRepo, OAuth2WebflowStateRepo};
use crate::repo::permission_share::{DbPermissionShareRepo, PermissionShareRepo};
use crate::repo::plan::{DbPlanRepo, PlanRepo};
use crate::repo::plugin::{DbPluginRepo, PluginRepo};
use crate::repo::registry_change::{DbRegistryChangeRepo, RegistryChangeRepo};
use crate::repo::report::{DbReportRepo, ReportRepo};
use crate::repo::resource_definition::{DbResourceDefinitionRepo, ResourceDefinitionRepo};
use crate::repo::retry_policy::{DbRetryPolicyRepo, RetryPolicyRepo};
use crate::repo::security_scheme::{DbSecuritySchemeRepo, SecuritySchemeRepo};
use crate::repo::token::{DbTokenRepo, TokenRepo};
use crate::repo::tool_middleware_release::{
    DbToolMiddlewareReleaseRepo, ToolMiddlewareReleaseRepo,
};
use crate::repo::tool_release::{DbToolReleaseRepo, ToolReleaseRepo};
use crate::repo::volume::{DbVolumeRepo, LoggedVolumeRepo, VolumeRepo};
use crate::services::account::AccountService;
use crate::services::account_resource_override::AccountResourceOverrideService;
use crate::services::account_usage::AccountUsageService;
use crate::services::agent_secret::AgentSecretService;
use crate::services::application::ApplicationService;
use crate::services::audit_sink::RegistryAuditSink;
use crate::services::auth::AuthService;
use crate::services::card::CardService;
use crate::services::card_store::CardStoreService;
use crate::services::card_token::{CardTokenService, NoopCardTokenRecoveryLog};
use crate::services::component::{ComponentService, ComponentWriteService};
use crate::services::component_compilation::ComponentCompilationService;
use crate::services::component_object_store::ComponentObjectStore;
use crate::services::component_resolver::ComponentResolverService;
use crate::services::deployment::{
    DeployedMcpService, DeployedRoutesService, DeploymentService, DeploymentWriteService,
};
use crate::services::domain_registration::DomainRegistrationService;
use crate::services::environment::EnvironmentService;
use crate::services::environment_plugin_grant::EnvironmentPluginGrantService;
use crate::services::environment_state::EnvironmentStateService;
use crate::services::environment_tool_grant::EnvironmentToolGrantService;
use crate::services::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrantService;
use crate::services::http_api_deployment::HttpApiDeploymentService;
use crate::services::limit::LimitService;
use crate::services::mcp_deployment::McpDeploymentService;
use crate::services::mcp_import::McpImportResolver;
use crate::services::mcp_oauth::McpOAuthService;
use crate::services::native_tool_catalog::{NativeToolCatalog, compiled_native_tools};
use crate::services::permission_share::PermissionShareService;
use crate::services::plan::PlanService;
use crate::services::plugin_registration::PluginRegistrationService;
use crate::services::registry_change_notifier::{
    PostgresRegistryChangeNotifier, RegistryChangeNotifier, SqliteRegistryChangeNotifier,
};
use crate::services::reports::ReportsService;
use crate::services::resource_definition::ResourceDefinitionService;
use crate::services::retry_policy::RetryPolicyService;
use crate::services::security_scheme::SecuritySchemeService;
use crate::services::token::TokenService;
use crate::services::tool_middleware_release::ToolMiddlewareReleaseService;
use crate::services::tool_release::ToolReleaseService;
use crate::services::volume::VolumeService;
use crate::startup::StartupProgress;
use anyhow::{Context, anyhow};
use golem_common::IntoAnyhow;
use golem_common::config::DbConfig;
use golem_common::model::golem_issuer::GolemIssuer;
use golem_service_base::config::BlobStorageConfig;
use golem_service_base::db;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::migration::{IncludedMigrationsDir, Migrations};
use golem_service_base::model::auth::audit::{AuditSink, DecisionAudit};
use golem_service_base::service::initial_agent_files::InitialAgentFilesService;
use golem_service_base::storage::blob::BlobStorage;
use golem_service_base::storage::blob::s3::{
    ConfiguredS3BlobStorageFactory, S3BlobStorageFactory, S3StartupNamespace,
};
use golem_service_base::storage::blob::sqlite::SqliteBlobStorage;
use include_dir::include_dir;
use std::sync::Arc;

static DB_MIGRATIONS: include_dir::Dir = include_dir!("$CARGO_MANIFEST_DIR/db/migration");

#[derive(Clone)]
pub struct Services {
    pub account_service: Arc<AccountService>,
    pub account_usage_service: Arc<AccountUsageService>,
    pub account_resource_override_service: Arc<AccountResourceOverrideService>,
    pub agent_secret_service: Arc<AgentSecretService>,
    pub application_service: Arc<ApplicationService>,
    pub auth_service: Arc<AuthService>,
    pub card_service: Arc<CardService>,
    pub card_store_service: Arc<CardStoreService>,
    pub card_token_service: Arc<CardTokenService>,
    pub limit_service: Arc<LimitService>,
    pub component_compilation_service: Arc<dyn ComponentCompilationService>,
    pub component_resolver_service: Arc<ComponentResolverService>,
    pub component_service: Arc<ComponentService>,
    pub component_write_service: Arc<ComponentWriteService>,
    pub deployed_routes_service: Arc<DeployedRoutesService>,
    pub deployed_mcp_service: Arc<DeployedMcpService>,
    pub registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
    pub registry_change_repo: Arc<dyn RegistryChangeRepo>,
    pub registry_change_lease: crate::config::RegistryLeaseConfig,
    pub deployment_service: Arc<DeploymentService>,
    pub deployment_write_service: Arc<DeploymentWriteService>,
    pub domain_registration_service: Arc<DomainRegistrationService>,
    pub environment_plugin_grant_service: Arc<EnvironmentPluginGrantService>,
    pub environment_tool_grant_service: Arc<EnvironmentToolGrantService>,
    pub environment_tool_middleware_grant_service: Arc<EnvironmentToolMiddlewareGrantService>,
    pub environment_service: Arc<EnvironmentService>,
    pub environment_state_service: Arc<EnvironmentStateService>,
    pub http_api_deployment_service: Arc<HttpApiDeploymentService>,
    /// The installation's Golem issuer: configured, stored, or generated and stored.
    pub golem_issuer: GolemIssuer,
    pub audit_sink: Arc<dyn AuditSink>,
    pub mcp_deployment_service: Arc<McpDeploymentService>,
    pub mcp_oauth_service: Arc<McpOAuthService>,
    pub mcp_import_resolver: Arc<McpImportResolver>,
    pub native_tool_catalog: Arc<NativeToolCatalog>,
    pub login_system: LoginSystem,
    pub permission_share_service: Arc<PermissionShareService>,
    pub plan_service: Arc<PlanService>,
    pub plugin_registration_service: Arc<PluginRegistrationService>,
    pub resource_definition_service: Arc<ResourceDefinitionService>,
    pub retry_policy_service: Arc<RetryPolicyService>,
    pub volume_service: Arc<VolumeService>,
    pub reports_service: Arc<ReportsService>,
    pub security_scheme_service: Arc<SecuritySchemeService>,
    pub token_service: Arc<TokenService>,
    pub tool_release_service: Arc<ToolReleaseService>,
    pub tool_middleware_release_service: Arc<ToolMiddlewareReleaseService>,
}

struct Repos {
    account_repo: Arc<dyn AccountRepo>,
    account_usage_repo: Arc<dyn AccountUsageRepo>,
    account_resource_override_repo: Arc<dyn AccountResourceOverrideRepo>,
    agent_secret_repo: Arc<dyn AgentSecretRepo>,
    application_repo: Arc<dyn ApplicationRepo>,
    card_repo: Arc<dyn CardRepo>,
    card_store_repo: Arc<dyn CardStoreRepo>,
    card_token_repo: Arc<dyn CardTokenRepo>,
    limit_repo: Arc<dyn LimitRepo>,
    component_repo: Arc<dyn ComponentRepo>,
    registry_change_repo: Arc<dyn RegistryChangeRepo>,
    deployment_repo: Arc<dyn DeploymentRepo>,
    domain_registration_repo: Arc<dyn DomainRegistrationRepo>,
    environment_plugin_grant_repo: Arc<dyn EnvironmentPluginGrantRepo>,
    environment_tool_grant_repo: Arc<dyn EnvironmentToolGrantRepo>,
    environment_tool_middleware_grant_repo: Arc<dyn EnvironmentToolMiddlewareGrantRepo>,
    environment_repo: Arc<dyn EnvironmentRepo>,
    http_api_deployment_repo: Arc<dyn HttpApiDeploymentRepo>,
    audit_staging_repo: Arc<dyn AuditStagingRepo>,
    installation_repo: Arc<dyn InstallationRepo>,
    mcp_deployment_repo: Arc<dyn McpDeploymentRepo>,
    mcp_oauth_grant_repo: Arc<dyn McpOAuthGrantRepo>,
    oauth2_token_repo: Arc<dyn OAuth2TokenRepo>,
    oauth2_webflow_state_repo: Arc<dyn OAuth2WebflowStateRepo>,
    permission_share_repo: Arc<dyn PermissionShareRepo>,
    plan_repo: Arc<dyn PlanRepo>,
    plugin_repo: Arc<dyn PluginRepo>,
    resource_definition_repo: Arc<dyn ResourceDefinitionRepo>,
    retry_policy_repo: Arc<dyn RetryPolicyRepo>,
    volume_repo: Arc<dyn VolumeRepo>,
    reports_repo: Arc<dyn ReportRepo>,
    security_scheme_repo: Arc<dyn SecuritySchemeRepo>,
    token_repo: Arc<dyn TokenRepo>,
    tool_release_repo: Arc<dyn ToolReleaseRepo>,
    tool_middleware_release_repo: Arc<dyn ToolMiddlewareReleaseRepo>,
}

impl Services {
    /// `builtin_artifact_shutdown` lets the caller stop built-in artifact resolution and wait
    /// for it to actually stop before proceeding to drop the owning Tokio runtime, such as when
    /// a server shutdown signal arrives during startup; see
    /// [`crate::services::builtin_artifact::BuiltinArtifactShutdown`].
    pub async fn new(
        config: &RegistryServiceConfig,
        join_set: &mut tokio::task::JoinSet<Result<(), anyhow::Error>>,
        startup_progress: &StartupProgress,
        builtin_artifact_shutdown: crate::services::builtin_artifact::BuiltinArtifactShutdown,
    ) -> anyhow::Result<Self> {
        Self::new_inner(
            config,
            join_set,
            Some((startup_progress, builtin_artifact_shutdown)),
            ConfiguredS3BlobStorageFactory::default(),
        )
        .await
    }

    #[doc(hidden)]
    pub async fn new_without_component_builtins(
        config: &RegistryServiceConfig,
        join_set: &mut tokio::task::JoinSet<Result<(), anyhow::Error>>,
    ) -> anyhow::Result<Self> {
        Self::new_inner(
            config,
            join_set,
            None,
            ConfiguredS3BlobStorageFactory::default(),
        )
        .await
    }

    async fn new_inner(
        config: &RegistryServiceConfig,
        join_set: &mut tokio::task::JoinSet<Result<(), anyhow::Error>>,
        component_builtins: Option<(
            &StartupProgress,
            crate::services::builtin_artifact::BuiltinArtifactShutdown,
        )>,
        blob_storage_factory: impl S3BlobStorageFactory,
    ) -> anyhow::Result<Self> {
        config.validate()?;
        let repos = make_repos(&config.db, join_set).await?;
        crate::services::registry_change_notifier::claim_lease_policy(
            repos.registry_change_repo.as_ref(),
            &config.registry_change_lease,
        )
        .await?;
        let golem_issuer = crate::services::installation::resolve_golem_issuer(
            repos.installation_repo.as_ref(),
            config.golem_issuer.clone(),
        )
        .await?;
        let audit_sink: Arc<dyn AuditSink> =
            Arc::new(RegistryAuditSink::new(repos.audit_staging_repo.clone()));
        let decisions = crate::services::decision::Decisions::new(
            golem_issuer.clone(),
            DecisionAudit::new(audit_sink.clone(), config.audit.retry_after),
        );

        let blob_storage = make_blob_storage(&config.blob_storage, blob_storage_factory).await?;

        let initial_agent_files = Arc::new(InitialAgentFilesService::new(blob_storage.clone()));
        let component_object_store = Arc::new(ComponentObjectStore::new(blob_storage.clone()));
        {
            let store = component_object_store.clone();
            let repo = repos.component_repo.clone();
            join_set.spawn(async move {
                store.run_upload_cleanup(repo.as_ref()).await;
                Ok(())
            });
        }

        let component_compilation_service =
            crate::services::component_compilation::configured(&config.component_compilation);

        let plan_service = Arc::new(PlanService::new(repos.plan_repo.clone()));
        plan_service
            .create_initial_plans(&config.initial_plans)
            .await
            .map_err(|e| e.into_anyhow())?;

        let default_plan_id = config
            .initial_plans
            .get("default")
            .ok_or(anyhow!("No default plan"))?
            .plan_id;

        let registry_change_notifier: Arc<dyn RegistryChangeNotifier> = match &config.db {
            DbConfig::Postgres(pg_config) => Arc::new(PostgresRegistryChangeNotifier::new(
                1024,
                repos.registry_change_repo.clone(),
                pg_config,
            )),
            _ => Arc::new(SqliteRegistryChangeNotifier::new(
                1024,
                repos.registry_change_repo.clone(),
            )),
        };

        let account_service = Arc::new(AccountService::new(
            repos.account_repo.clone(),
            plan_service.clone(),
            default_plan_id,
            registry_change_notifier.clone(),
            decisions.clone(),
        ));
        account_service
            .create_initial_accounts(&config.initial_accounts)
            .await
            .map_err(|e| e.into_anyhow())?;

        let account_resource_override_service = Arc::new(AccountResourceOverrideService::new(
            repos.account_resource_override_repo.clone(),
            account_service.clone(),
        ));
        // Distributed registry and executor services are guaranteed to share the S3 namespace.
        // Process-local and filesystem backends may point at different storage, where a sweep
        // would incorrectly replace valid incremental usage with zero.
        let blob_storage_reconciliation_enabled =
            matches!(&config.blob_storage, BlobStorageConfig::S3(_));
        let account_usage_service = Arc::new(AccountUsageService::new(
            repos.account_usage_repo,
            account_service.clone(),
            repos.environment_repo.clone(),
            blob_storage,
            blob_storage_reconciliation_enabled,
            crate::services::account_usage::BLOB_STORAGE_RECONCILIATION_INTERVAL,
        ));

        let token_service = Arc::new(TokenService::new(
            repos.token_repo,
            account_service.clone(),
            registry_change_notifier.clone(),
            decisions.clone(),
        ));
        {
            let initial_tokens = config
                .initial_accounts
                .values()
                .filter_map(|v| v.token.clone().map(|token| (v.id, token)))
                .collect::<Vec<_>>();
            token_service
                .create_initial_tokens(&initial_tokens)
                .await
                .map_err(|e| e.into_anyhow())?;
        }

        let builtin_plugin_owner_account_id = config
            .initial_accounts
            .get("builtin_plugin_owner")
            .map(|account| account.id)
            .ok_or(anyhow!(
                "No builtin_plugin_owner account found in initial_accounts"
            ))?;

        let builtin_tool_owner_account_id = config
            .initial_accounts
            .get("builtin_tool_owner")
            .map(|account| account.id)
            .ok_or(anyhow!(
                "No builtin_tool_owner account found in initial_accounts"
            ))?;

        let application_service = Arc::new(ApplicationService::new(
            repos.application_repo.clone(),
            account_service.clone(),
            account_usage_service.clone(),
            registry_change_notifier.clone(),
            decisions.clone(),
        ));

        let environment_service = Arc::new(EnvironmentService::new(
            repos.environment_repo.clone(),
            application_service.clone(),
            account_usage_service.clone(),
            repos.plugin_repo.clone(),
            builtin_plugin_owner_account_id,
            registry_change_notifier.clone(),
            decisions.clone(),
        ));

        let permission_share_service = Arc::new(PermissionShareService::new(
            repos.permission_share_repo.clone(),
            account_service.clone(),
            registry_change_notifier.clone(),
        ));

        let auth_service = Arc::new(AuthService::new(
            repos.account_repo.clone(),
            account_service.clone(),
            repos.card_repo.clone(),
            permission_share_service.clone(),
        ));

        let native_tool_catalog = Arc::new(NativeToolCatalog::default());
        let deployment_service = Arc::new(DeploymentService::new(
            environment_service.clone(),
            application_service.clone(),
            repos.deployment_repo.clone(),
            native_tool_catalog.clone(),
        ));

        let component_service = Arc::new(ComponentService::new(
            repos.component_repo.clone(),
            component_object_store.clone(),
            environment_service.clone(),
            deployment_service.clone(),
        ));

        let card_store_service = Arc::new(CardStoreService::new(
            repos.card_store_repo.clone(),
            golem_issuer.clone(),
        ));
        let limit_service = Arc::new(LimitService::new(
            repos.limit_repo.clone(),
            golem_issuer.clone(),
        ));

        let card_token_service = Arc::new(CardTokenService::new(
            repos.card_token_repo.clone(),
            Arc::new(NoopCardTokenRecoveryLog),
        ));

        let card_service = Arc::new(CardService::new(
            repos.card_repo.clone(),
            account_service.clone(),
            permission_share_service.clone(),
            component_service.clone(),
            environment_service.clone(),
            registry_change_notifier.clone(),
            decisions.clone(),
        ));

        let plugin_registration_service = Arc::new(PluginRegistrationService::new(
            repos.plugin_repo.clone(),
            account_service.clone(),
            component_service.clone(),
        ));

        let environment_plugin_grant_service = Arc::new(EnvironmentPluginGrantService::new(
            repos.environment_plugin_grant_repo.clone(),
            environment_service.clone(),
            plugin_registration_service.clone(),
            builtin_plugin_owner_account_id,
        ));

        let tool_release_service = Arc::new(ToolReleaseService::new(
            repos.tool_release_repo.clone(),
            account_service.clone(),
            component_service.clone(),
            builtin_tool_owner_account_id,
        ));

        let environment_tool_grant_service = Arc::new(EnvironmentToolGrantService::new(
            repos.environment_tool_grant_repo.clone(),
            environment_service.clone(),
            tool_release_service.clone(),
        ));

        let tool_middleware_release_service = Arc::new(ToolMiddlewareReleaseService::new(
            repos.tool_middleware_release_repo.clone(),
            account_service.clone(),
            component_service.clone(),
            builtin_tool_owner_account_id,
        ));
        let environment_tool_middleware_grant_service =
            Arc::new(EnvironmentToolMiddlewareGrantService::new(
                repos.environment_tool_middleware_grant_repo.clone(),
                environment_service.clone(),
                tool_middleware_release_service.clone(),
            ));

        let component_write_service = Arc::new(ComponentWriteService::new(
            repos.component_repo.clone(),
            component_object_store,
            component_compilation_service.clone(),
            initial_agent_files.clone(),
            account_usage_service.clone(),
            environment_service.clone(),
            environment_plugin_grant_service.clone(),
            registry_change_notifier.clone(),
            config.component_file_upload.max_concurrent_files,
            config.component_file_upload.max_uncompressed_file_size,
            config.component_file_upload.max_uncompressed_archive_size,
        ));

        let login_system = LoginSystem::new(
            &config.login,
            account_service.clone(),
            token_service.clone(),
            repos.oauth2_token_repo.clone(),
            repos.oauth2_webflow_state_repo.clone(),
        )?;

        let reports_service = Arc::new(ReportsService::new(
            repos.reports_repo.clone(),
            decisions.clone(),
        ));

        let component_resolver_service = Arc::new(ComponentResolverService::new(
            account_service.clone(),
            application_service.clone(),
            environment_service.clone(),
            component_service.clone(),
        ));

        let domain_registration_service = Arc::new(DomainRegistrationService::new(
            repos.domain_registration_repo.clone(),
            environment_service.clone(),
            registry_change_notifier.clone(),
            config.domain_registration.clone(),
            decisions.clone(),
        )?);

        let security_scheme_service = Arc::new(SecuritySchemeService::new(
            repos.security_scheme_repo.clone(),
            repos.deployment_repo.clone(),
            environment_service.clone(),
            registry_change_notifier.clone(),
            config.security_scheme.strict_issuer_url_validation,
        ));

        let mcp_oauth_service = Arc::new(McpOAuthService::new(
            repos.environment_repo.clone(),
            repos.deployment_repo.clone(),
            repos.security_scheme_repo.clone(),
            repos.mcp_oauth_grant_repo.clone(),
            config.mcp_oauth,
            account_usage_service.clone(),
        ));
        let mcp_import_resolver = Arc::new(McpImportResolver::new(
            mcp_oauth_service.clone(),
            config.mcp_import,
        )?);
        McpImportResolver::start_background_tasks(&mcp_import_resolver, join_set);

        let http_api_deployment_service = Arc::new(HttpApiDeploymentService::new(
            repos.http_api_deployment_repo.clone(),
            repos.mcp_deployment_repo.clone(),
            environment_service.clone(),
            deployment_service.clone(),
            domain_registration_service.clone(),
        ));

        let mcp_deployment_service = Arc::new(McpDeploymentService::new(
            repos.mcp_deployment_repo.clone(),
            repos.http_api_deployment_repo.clone(),
            environment_service.clone(),
            deployment_service.clone(),
            domain_registration_service.clone(),
        ));

        let resource_definition_service = Arc::new(ResourceDefinitionService::new(
            environment_service.clone(),
            repos.resource_definition_repo.clone(),
            registry_change_notifier.clone(),
        ));

        let agent_secret_service = Arc::new(AgentSecretService::new(
            repos.agent_secret_repo.clone(),
            environment_service.clone(),
            registry_change_notifier.clone(),
            decisions.clone(),
        ));

        let retry_policy_service = Arc::new(RetryPolicyService::new(
            repos.retry_policy_repo.clone(),
            environment_service.clone(),
            registry_change_notifier.clone(),
        ));
        let volume_service = Arc::new(VolumeService::new(
            repos.volume_repo,
            environment_service.clone(),
        ));

        let deployment_write_service = Arc::new(DeploymentWriteService::new(
            environment_service.clone(),
            repos.deployment_repo.clone(),
            component_service.clone(),
            component_write_service.clone(),
            http_api_deployment_service.clone(),
            mcp_deployment_service.clone(),
            agent_secret_service.clone(),
            registry_change_notifier.clone(),
            security_scheme_service.clone(),
            resource_definition_service.clone(),
            retry_policy_service.clone(),
            environment_tool_grant_service.clone(),
            tool_release_service.clone(),
            environment_tool_middleware_grant_service.clone(),
            tool_middleware_release_service.clone(),
            native_tool_catalog.clone(),
            mcp_import_resolver.clone(),
            config.durable_stream_routes.clone(),
            decisions.clone(),
        ));

        let deployed_routes_service =
            Arc::new(DeployedRoutesService::new(repos.deployment_repo.clone()));

        let deployed_mcp_service = Arc::new(DeployedMcpService::new(
            repos.deployment_repo.clone(),
            repos.security_scheme_repo.clone(),
        ));

        let environment_state_service = Arc::new(EnvironmentStateService::new(
            deployment_service.clone(),
            agent_secret_service.clone(),
            retry_policy_service.clone(),
        ));

        registry_change_notifier.start_background_tasks(join_set);

        {
            let cleanup_repo = repos.registry_change_repo.clone();
            let cleanup_retention = config.deployment_events.retention;
            let cleanup_interval = config.deployment_events.cleanup_interval;
            join_set.spawn(async move {
                cleanup_repo
                    .run_cleanup_loop(cleanup_retention, cleanup_interval)
                    .await
            });
        }

        {
            let cleanup_repo = repos.account_resource_override_repo.clone();
            let cleanup_interval = config.resource_grants.cleanup_interval;
            join_set.spawn(async move {
                cleanup_repo
                    .run_admin_grant_cleanup_loop(cleanup_interval)
                    .await
            });
        }

        if let Some((startup_progress, builtin_artifact_shutdown)) = component_builtins {
            let artifact_resolver =
                crate::services::builtin_artifact::BuiltinArtifactResolver::new(
                    &config.builtin_artifacts,
                    startup_progress.clone(),
                    builtin_artifact_shutdown,
                )?;
            crate::services::builtin_plugin_provisioner::provision_builtin_plugins(
                &config.builtin_plugins,
                &artifact_resolver,
                startup_progress,
                builtin_plugin_owner_account_id,
                &repos.plugin_repo,
                &auth_service,
                &application_service,
                &environment_service,
                &component_service,
                &component_write_service,
                &deployment_service,
                &deployment_write_service,
                &plugin_registration_service,
            )
            .await
            .map_err(|error| anyhow::anyhow!("Failed to provision built-in plugins: {error}"))?;

            crate::services::builtin_tool_provisioner::provision_builtin_tools(
                &artifact_resolver,
                startup_progress,
                builtin_tool_owner_account_id,
                &auth_service,
                &application_service,
                &environment_service,
                &component_service,
                &component_write_service,
                &deployment_service,
                &deployment_write_service,
                &tool_release_service,
                &tool_middleware_release_service,
            )
            .await
            .map_err(|error| anyhow::anyhow!("Failed to provision built-in tools: {error}"))?;
        }

        let builtin_tool_owner = &config.initial_accounts["builtin_tool_owner"];
        native_tool_catalog
            .provision(
                compiled_native_tools(),
                golem_common::model::account::AccountSummary {
                    id: builtin_tool_owner.id,
                    name: builtin_tool_owner.name.clone(),
                    email: builtin_tool_owner.email.clone(),
                },
                &tool_release_service,
            )
            .await
            .map_err(|error| anyhow::anyhow!("Failed to provision native tools: {error}"))?;

        Ok(Self {
            golem_issuer,
            audit_sink,
            account_service,
            account_usage_service,
            account_resource_override_service,
            agent_secret_service,
            application_service,
            auth_service,
            card_service,
            card_store_service,
            card_token_service,
            limit_service,
            component_compilation_service,
            component_resolver_service,
            component_service,
            component_write_service,
            deployed_routes_service,
            deployed_mcp_service,
            registry_change_notifier,
            registry_change_repo: repos.registry_change_repo,
            registry_change_lease: config.registry_change_lease.clone(),
            resource_definition_service,
            retry_policy_service,
            volume_service,
            deployment_service,
            deployment_write_service,
            domain_registration_service,
            environment_plugin_grant_service,
            environment_tool_grant_service,
            environment_tool_middleware_grant_service,
            environment_service,
            environment_state_service,
            http_api_deployment_service,
            mcp_deployment_service,
            mcp_oauth_service,
            mcp_import_resolver,
            native_tool_catalog,
            login_system,
            permission_share_service,
            plan_service,
            plugin_registration_service,
            reports_service,
            security_scheme_service,
            token_service,
            tool_release_service,
            tool_middleware_release_service,
        })
    }
}

async fn make_repos(
    db_config: &DbConfig,
    join_set: &mut tokio::task::JoinSet<Result<(), anyhow::Error>>,
) -> anyhow::Result<Repos> {
    let migrations = IncludedMigrationsDir::new(&DB_MIGRATIONS);

    match db_config {
        DbConfig::Postgres(postgres_config) => {
            db::postgres::migrate(postgres_config, migrations.postgres_migrations())
                .await
                .context("Postgres DB migration")?;

            let db_pool: PostgresPool = PostgresPool::configured(postgres_config).await?;

            let pool_for_metrics = db_pool.clone();
            join_set.spawn(async move { pool_for_metrics.run_metrics_loop("registry").await });

            let account_repo = Arc::new(DbAccountRepo::logged(db_pool.clone()));
            let account_usage_repo = Arc::new(DbAccountUsageRepo::logged(db_pool.clone()));
            let account_resource_override_repo =
                Arc::new(DbAccountResourceOverrideRepo::logged(db_pool.clone()));
            let agent_secret_repo = Arc::new(DbAgentSecretRepo::logged(db_pool.clone()));
            let application_repo = Arc::new(DbApplicationRepo::logged(db_pool.clone()));
            let card_repo = Arc::new(DbCardRepo::logged(db_pool.clone()));
            let component_repo = Arc::new(DbComponentRepo::logged(db_pool.clone()));
            let environment_repo = Arc::new(DbEnvironmentRepo::logged(db_pool.clone()));
            let plan_repo = Arc::new(DbPlanRepo::logged(db_pool.clone()));
            let token_repo = Arc::new(DbTokenRepo::logged(db_pool.clone()));
            let oauth2_token_repo = Arc::new(DbOAuth2TokenRepo::logged(db_pool.clone()));
            let oauth2_webflow_state_repo =
                Arc::new(DbOAuth2WebflowStateRepo::logged(db_pool.clone()));
            let permission_share_repo = Arc::new(DbPermissionShareRepo::logged(db_pool.clone()));
            let reports_repo = Arc::new(DbReportRepo::logged(db_pool.clone()));
            let plugin_repo = Arc::new(DbPluginRepo::logged(db_pool.clone()));
            let environment_plugin_grant_repo =
                Arc::new(DbEnvironmentPluginGrantRepo::logged(db_pool.clone()));
            let environment_tool_grant_repo =
                Arc::new(DbEnvironmentToolGrantRepo::logged(db_pool.clone()));
            let tool_release_repo = Arc::new(DbToolReleaseRepo::logged(db_pool.clone()));
            let tool_middleware_release_repo =
                Arc::new(DbToolMiddlewareReleaseRepo::logged(db_pool.clone()));
            let environment_tool_middleware_grant_repo = Arc::new(
                DbEnvironmentToolMiddlewareGrantRepo::logged(db_pool.clone()),
            );
            let deployment_repo = Arc::new(DbDeploymentRepo::logged(db_pool.clone()));
            let domain_registration_repo =
                Arc::new(DbDomainRegistrationRepo::logged(db_pool.clone()));
            let security_scheme_repo = Arc::new(DbSecuritySchemeRepo::logged(db_pool.clone()));
            let http_api_deployment_repo =
                Arc::new(DbHttpApiDeploymentRepo::logged(db_pool.clone()));
            let audit_staging_repo = Arc::new(DbAuditStagingRepo::logged(db_pool.clone()));
            let card_store_repo = Arc::new(DbCardStoreRepo::logged(db_pool.clone()));
            let card_token_repo = Arc::new(DbCardTokenRepo::logged(db_pool.clone()));
            let limit_repo = Arc::new(DbLimitRepo::logged(db_pool.clone()));
            let installation_repo = Arc::new(DbInstallationRepo::logged(db_pool.clone()));
            let mcp_deployment_repo = Arc::new(DbMcpDeploymentRepo::logged(db_pool.clone()));
            let mcp_oauth_grant_repo = Arc::new(DbMcpOAuthGrantRepo::new(db_pool.clone()));
            let registry_change_repo = Arc::new(DbRegistryChangeRepo::new(db_pool.clone()));
            let resource_definition_repo =
                Arc::new(DbResourceDefinitionRepo::logged(db_pool.clone()));
            let retry_policy_repo = Arc::new(DbRetryPolicyRepo::logged(db_pool.clone()));

            Ok(Repos {
                account_repo,
                account_usage_repo,
                account_resource_override_repo,
                agent_secret_repo,
                application_repo,
                card_repo: card_repo.clone(),
                card_store_repo,
                card_token_repo,
                limit_repo,
                component_repo,
                registry_change_repo,
                deployment_repo,
                domain_registration_repo,
                environment_plugin_grant_repo,
                environment_tool_grant_repo,
                environment_tool_middleware_grant_repo,
                environment_repo,
                http_api_deployment_repo,
                audit_staging_repo,
                installation_repo,
                mcp_deployment_repo,
                mcp_oauth_grant_repo,
                oauth2_token_repo,
                oauth2_webflow_state_repo,
                permission_share_repo,
                plan_repo,
                plugin_repo,
                resource_definition_repo,
                retry_policy_repo,
                volume_repo: Arc::new(LoggedVolumeRepo::new(DbVolumeRepo::new(db_pool.clone()))),
                reports_repo,
                security_scheme_repo,
                token_repo,
                tool_release_repo,
                tool_middleware_release_repo,
            })
        }
        DbConfig::Sqlite(sqlite_config) => {
            db::sqlite::migrate(sqlite_config, migrations.sqlite_migrations())
                .await
                .context("Sqlite DB migration")?;

            let db_pool = SqlitePool::configured(sqlite_config).await?;

            let account_repo = Arc::new(DbAccountRepo::logged(db_pool.clone()));
            let account_usage_repo = Arc::new(DbAccountUsageRepo::logged(db_pool.clone()));
            let account_resource_override_repo =
                Arc::new(DbAccountResourceOverrideRepo::logged(db_pool.clone()));
            let agent_secret_repo = Arc::new(DbAgentSecretRepo::logged(db_pool.clone()));
            let application_repo = Arc::new(DbApplicationRepo::logged(db_pool.clone()));
            let card_repo = Arc::new(DbCardRepo::logged(db_pool.clone()));
            let component_repo = Arc::new(DbComponentRepo::logged(db_pool.clone()));
            let environment_repo = Arc::new(DbEnvironmentRepo::logged(db_pool.clone()));
            let plan_repo = Arc::new(DbPlanRepo::logged(db_pool.clone()));
            let token_repo = Arc::new(DbTokenRepo::logged(db_pool.clone()));
            let oauth2_token_repo = Arc::new(DbOAuth2TokenRepo::logged(db_pool.clone()));
            let oauth2_webflow_state_repo =
                Arc::new(DbOAuth2WebflowStateRepo::logged(db_pool.clone()));
            let permission_share_repo = Arc::new(DbPermissionShareRepo::logged(db_pool.clone()));
            let reports_repo = Arc::new(DbReportRepo::logged(db_pool.clone()));
            let plugin_repo = Arc::new(DbPluginRepo::logged(db_pool.clone()));
            let environment_plugin_grant_repo =
                Arc::new(DbEnvironmentPluginGrantRepo::logged(db_pool.clone()));
            let environment_tool_grant_repo =
                Arc::new(DbEnvironmentToolGrantRepo::logged(db_pool.clone()));
            let tool_release_repo = Arc::new(DbToolReleaseRepo::logged(db_pool.clone()));
            let tool_middleware_release_repo =
                Arc::new(DbToolMiddlewareReleaseRepo::logged(db_pool.clone()));
            let environment_tool_middleware_grant_repo = Arc::new(
                DbEnvironmentToolMiddlewareGrantRepo::logged(db_pool.clone()),
            );
            let deployment_repo = Arc::new(DbDeploymentRepo::logged(db_pool.clone()));
            let domain_registration_repo =
                Arc::new(DbDomainRegistrationRepo::logged(db_pool.clone()));
            let security_scheme_repo = Arc::new(DbSecuritySchemeRepo::logged(db_pool.clone()));
            let http_api_deployment_repo =
                Arc::new(DbHttpApiDeploymentRepo::logged(db_pool.clone()));
            let audit_staging_repo = Arc::new(DbAuditStagingRepo::logged(db_pool.clone()));
            let card_store_repo = Arc::new(DbCardStoreRepo::logged(db_pool.clone()));
            let card_token_repo = Arc::new(DbCardTokenRepo::logged(db_pool.clone()));
            let limit_repo = Arc::new(DbLimitRepo::logged(db_pool.clone()));
            let installation_repo = Arc::new(DbInstallationRepo::logged(db_pool.clone()));
            let mcp_deployment_repo = Arc::new(DbMcpDeploymentRepo::logged(db_pool.clone()));
            let mcp_oauth_grant_repo = Arc::new(DbMcpOAuthGrantRepo::new(db_pool.clone()));
            let registry_change_repo = Arc::new(DbRegistryChangeRepo::new(db_pool.clone()));
            let resource_definition_repo =
                Arc::new(DbResourceDefinitionRepo::logged(db_pool.clone()));
            let retry_policy_repo = Arc::new(DbRetryPolicyRepo::logged(db_pool.clone()));

            Ok(Repos {
                account_repo,
                account_usage_repo,
                account_resource_override_repo,
                agent_secret_repo,
                application_repo,
                card_repo: card_repo.clone(),
                card_store_repo,
                card_token_repo,
                limit_repo,
                component_repo,
                registry_change_repo,
                deployment_repo,
                domain_registration_repo,
                environment_plugin_grant_repo,
                environment_tool_grant_repo,
                environment_tool_middleware_grant_repo,
                environment_repo,
                http_api_deployment_repo,
                audit_staging_repo,
                installation_repo,
                mcp_deployment_repo,
                mcp_oauth_grant_repo,
                oauth2_token_repo,
                oauth2_webflow_state_repo,
                permission_share_repo,
                plan_repo,
                plugin_repo,
                resource_definition_repo,
                retry_policy_repo,
                volume_repo: Arc::new(LoggedVolumeRepo::new(DbVolumeRepo::new(db_pool.clone()))),
                reports_repo,
                security_scheme_repo,
                token_repo,
                tool_release_repo,
                tool_middleware_release_repo,
            })
        }
    }
}

async fn make_blob_storage(
    blob_storage_config: &BlobStorageConfig,
    blob_storage_factory: impl S3BlobStorageFactory,
) -> anyhow::Result<Arc<dyn BlobStorage>> {
    match blob_storage_config {
        BlobStorageConfig::S3(config) => {
            blob_storage_factory
                .create(
                    config.clone(),
                    &[
                        S3StartupNamespace::Components,
                        S3StartupNamespace::InitialAgentFiles,
                    ],
                )
                .await
        }
        BlobStorageConfig::LocalFileSystem(config) => {
            let blob_storage =
                golem_service_base::storage::blob::fs::FileSystemBlobStorage::new(&config.root)
                    .await?;
            Ok(Arc::new(blob_storage))
        }
        BlobStorageConfig::Sqlite(sqlite) => {
            let pool = SqlitePool::configured(sqlite).await?;
            let blob_storage = SqliteBlobStorage::new(pool.clone()).await?;
            Ok(Arc::new(blob_storage))
        }
        BlobStorageConfig::InMemory(_) => {
            let blob_storage =
                golem_service_base::storage::blob::memory::InMemoryBlobStorage::new();
            Ok(Arc::new(blob_storage))
        }
        _ => Err(anyhow!("Unsupported blob storage configuration")),
    }
}

#[cfg(test)]
mod tests;
