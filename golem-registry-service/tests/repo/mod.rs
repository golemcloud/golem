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
use futures::FutureExt;
use golem_common::model::account::AccountId;
use golem_common::model::card::{
    CardId, CardManagedBy, CardManagedByAccountRoot, CardManagedByEnvironmentDefault,
};
use golem_common::model::environment::EnvironmentId;
use golem_registry_service::config::OAuth2Config;
use golem_registry_service::model::login::ExternalLogin;
use golem_registry_service::repo::account::{AccountRepo, DbAccountRepo};
use golem_registry_service::repo::account_resource_override::AccountResourceOverrideRepo;
use golem_registry_service::repo::account_tree::AccountTreeRepo;
use golem_registry_service::repo::account_usage::AccountUsageRepo;
use golem_registry_service::repo::agent_secret::AgentSecretRepo;
use golem_registry_service::repo::application::ApplicationRepo;
use golem_registry_service::repo::audit_staging::{AuditStagingRepo, DbAuditStagingRepo};
use golem_registry_service::repo::component::ComponentRepo;
use golem_registry_service::repo::deployment::DeploymentRepo;
use golem_registry_service::repo::environment::EnvironmentRepo;
use golem_registry_service::repo::environment_tool_grant::EnvironmentToolGrantRepo;
use golem_registry_service::repo::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrantRepo;
use golem_registry_service::repo::http_api_deployment::HttpApiDeploymentRepo;
use golem_registry_service::repo::installation::InstallationRepo;
use golem_registry_service::repo::mcp_deployment::McpDeploymentRepo;
use golem_registry_service::repo::model::account::{
    AccountExtRevisionRecord, AccountRevisionRecord,
};
use golem_registry_service::repo::model::application::{
    ApplicationExtRevisionRecord, ApplicationRevisionRecord, ApplicationScopedExtRevisionRecord,
};
use golem_registry_service::repo::model::audit::DeletableRevisionAuditFields;
use golem_registry_service::repo::model::card::CardRecord;
use golem_registry_service::repo::model::environment::{
    EnvironmentExtRevisionRecord, EnvironmentRevisionRecord, EnvironmentScopedExtRevisionRecord,
};
use golem_registry_service::repo::model::new_repo_uuid;
use golem_registry_service::repo::model::plan::PlanRecord;
use golem_registry_service::repo::oauth2_token::{DbOAuth2TokenRepo, OAuth2TokenRepo};
use golem_registry_service::repo::oauth2_webflow_state::{
    DbOAuth2WebflowStateRepo, OAuth2WebflowStateRepo,
};
use golem_registry_service::repo::plan::{DbPlanRepo, PlanRepo};
use golem_registry_service::repo::plan_storage::PlanStorageRepo;
use golem_registry_service::repo::plugin::PluginRepo;
use golem_registry_service::repo::registry_change::{
    ChangeEventId, DbRegistryChangeRepo, NewRegistryChangeEvent, RegistryChangeRepo,
};
use golem_registry_service::repo::retry_policy::RetryPolicyRepo;
use golem_registry_service::repo::token::{DbTokenRepo, TokenRepo};
use golem_registry_service::repo::tool_middleware_release::ToolMiddlewareReleaseRepo;
use golem_registry_service::repo::tool_release::ToolReleaseRepo;
use golem_registry_service::services::account::AccountService;
use golem_registry_service::services::account_usage::AccountUsageService;
use golem_registry_service::services::audit_sink::RegistryAuditSink;
use golem_registry_service::services::decision::Decisions;
use golem_registry_service::services::oauth2::OAuth2Service;
use golem_registry_service::services::oauth2_github_client::{
    OAuth2GithubClient, OAuth2GithubClientError,
};
use golem_registry_service::services::plan::PlanService;
use golem_registry_service::services::registry_change_notifier::RegistryChangeNotifier;
use golem_registry_service::services::token::TokenService;
use golem_service_base::db::Pool;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::model::auth::audit::{
    AuditRecord, AuditSink, AuditSinkError, DecisionAudit,
};
use golem_service_base::repo::SqlDateTime;
use golem_service_base::storage::blob::BlobStorage;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, sequential_suite};
use uuid::Uuid;

pub mod account_tree;
pub mod common;
pub mod notifier_reconnect;
pub mod permission_share;
pub mod plan_storage;
pub mod postgres;
pub mod resource_usage_reload;
pub mod sqlite;
mod volumes;

inherit_test_dep!(Tracing);

sequential_suite!(postgres);
sequential_suite!(sqlite);

pub struct Deps {
    pub account_repo: Box<dyn AccountRepo>,
    pub account_usage_repo: std::sync::Arc<dyn AccountUsageRepo>,
    pub account_resource_override_repo: std::sync::Arc<dyn AccountResourceOverrideRepo>,
    pub account_tree_repo: Arc<dyn AccountTreeRepo>,
    pub plan_storage_repo: Arc<dyn PlanStorageRepo>,
    pub agent_secret_repo: Box<dyn AgentSecretRepo>,
    pub retry_policy_repo: Box<dyn RetryPolicyRepo>,
    pub installation_repo: Box<dyn InstallationRepo>,
    pub audit_staging_repo: Box<dyn AuditStagingRepo>,
    pub application_repo: Box<dyn ApplicationRepo>,
    pub environment_repo: Arc<dyn EnvironmentRepo>,
    pub blob_storage: Arc<dyn BlobStorage>,
    pub environment_tool_grant_repo: Box<dyn EnvironmentToolGrantRepo>,
    pub environment_tool_middleware_grant_repo: Box<dyn EnvironmentToolMiddlewareGrantRepo>,
    pub plan_repo: Box<dyn PlanRepo>,
    pub component_repo: Box<dyn ComponentRepo>,
    pub http_api_deployment_repo: Box<dyn HttpApiDeploymentRepo>,
    pub mcp_deployment_repo: Box<dyn McpDeploymentRepo>,
    pub deployment_repo: Box<dyn HttpApiDeploymentRepo>,
    pub full_deployment_repo: Box<dyn DeploymentRepo>,
    pub plugin_repo: Box<dyn PluginRepo>,
    pub registry_change_repo: Box<dyn RegistryChangeRepo>,
    pub tool_release_repo: Box<dyn ToolReleaseRepo>,
    pub tool_middleware_release_repo: Box<dyn ToolMiddlewareReleaseRepo>,
    pub test_db: TestDb,
    pub routing_test_db: TestDb,
}

pub enum TestDb {
    Postgres(PostgresPool),
    Sqlite(SqlitePool),
}

struct NoopRegistryChangeNotifier {
    sender: tokio::sync::broadcast::Sender<
        golem_registry_service::repo::registry_change::RegistryChangeEvent,
    >,
}

impl NoopRegistryChangeNotifier {
    fn new() -> Self {
        let (sender, _) = tokio::sync::broadcast::channel(1);
        Self { sender }
    }
}

impl RegistryChangeNotifier for NoopRegistryChangeNotifier {
    fn signal_new_events_available(&self) {}

    fn subscribe(
        &self,
    ) -> tokio::sync::broadcast::Receiver<
        golem_registry_service::repo::registry_change::RegistryChangeEvent,
    > {
        self.sender.subscribe()
    }
}

impl Deps {
    pub fn registry_change_repo_for_notifier(&self) -> std::sync::Arc<dyn RegistryChangeRepo> {
        match &self.test_db {
            TestDb::Postgres(pool) => std::sync::Arc::new(DbRegistryChangeRepo::new(pool.clone())),
            TestDb::Sqlite(pool) => std::sync::Arc::new(DbRegistryChangeRepo::new(pool.clone())),
        }
    }

    pub fn test_registry_change_notifier(&self) -> std::sync::Arc<dyn RegistryChangeNotifier> {
        std::sync::Arc::new(NoopRegistryChangeNotifier::new())
    }

    pub async fn record_registry_change_event(
        &self,
        event: NewRegistryChangeEvent,
    ) -> ChangeEventId {
        match &self.test_db {
            TestDb::Postgres(pool) => pool
                .with_tx_err("registry_change", "record_change_event_test", |tx| {
                    async move {
                        DbRegistryChangeRepo::<PostgresPool>::create_change_event_in_tx(tx, &event)
                            .await
                    }
                    .boxed()
                })
                .await
                .expect("failed to insert registry change event"),
            TestDb::Sqlite(pool) => pool
                .with_tx_err("registry_change", "record_change_event_test", |tx| {
                    async move {
                        DbRegistryChangeRepo::<SqlitePool>::create_change_event_in_tx(tx, &event)
                            .await
                    }
                    .boxed()
                })
                .await
                .expect("failed to insert registry change event"),
        }
    }

    pub async fn setup(&self) {
        self.plan_repo
            .create_or_update(PlanRecord {
                plan_id: self.test_plan_id(),
                name: "MAIN_TEST_PLAN".to_string(),
                total_app_count: 3.into(),
                total_env_count: 10.into(),
                total_component_count: 15.into(),
                total_worker_connection_count: 25.into(),
                total_component_storage_bytes: 1000.into(),
                total_blob_storage_bytes: 1_000_000_000_000_000_000u64.into(),
                monthly_component_upload_limit_bytes: 3000.into(),
                max_memory_per_worker: 4000.into(),
                max_memory_per_worker_ceiling: u64::MAX.into(),
                max_memory_per_worker_user_configurable: true,
                monthly_compute_gcu: 2.into(),
                monthly_memory_gb_seconds: 6000.into(),
                monthly_durable_storage_gb_month: 3.into(),
                monthly_ephemeral_storage_gb_month: 4.into(),
                overage_eligible: false,
                max_table_elements_per_worker: 16384.into(),
                max_disk_space_per_worker_enabled: true,
                max_disk_space_per_worker: 1073741824.into(),
                max_disk_space_per_worker_ceiling: 1073741824.into(),
                max_disk_space_per_worker_user_configurable: false,
                per_invocation_http_call_limit: u64::MAX.into(),
                per_invocation_rpc_call_limit: u64::MAX.into(),
                monthly_http_call_limit: 5000.into(),
                monthly_rpc_call_limit: 5000.into(),
                max_concurrent_agents_per_executor: 1_000_000_000_000_000_000u64.into(),
                oplog_writes_per_second: 1_000_000_000_000_000_000u64.into(),
            })
            .await
            .unwrap();
    }

    pub fn test_plan_id(&self) -> Uuid {
        Uuid::from_str("e449dca1-cf07-4270-a8a2-6bcfc6528038").unwrap()
    }

    pub fn account_usage_service(&self) -> AccountUsageService {
        self.account_usage_service_with_reconciliation_interval(
            golem_registry_service::services::account_usage::BLOB_STORAGE_RECONCILIATION_INTERVAL,
        )
    }

    pub fn account_usage_service_with_reconciliation_interval(
        &self,
        reconciliation_interval: std::time::Duration,
    ) -> AccountUsageService {
        AccountUsageService::new(
            self.account_usage_repo.clone(),
            self.account_service(),
            self.environment_repo.clone(),
            self.blob_storage.clone(),
            true,
            reconciliation_interval,
        )
    }

    pub fn plan_service(&self) -> PlanService {
        match &self.test_db {
            TestDb::Postgres(pool) => PlanService::new(Arc::new(DbPlanRepo::new(pool.clone()))),
            TestDb::Sqlite(pool) => PlanService::new(Arc::new(DbPlanRepo::new(pool.clone()))),
        }
    }

    pub fn account_service(&self) -> Arc<AccountService> {
        match &self.test_db {
            TestDb::Postgres(pool) => self.account_service_for_pool(pool.clone()),
            TestDb::Sqlite(pool) => self.account_service_for_pool(pool.clone()),
        }
    }

    /// An OAuth2 service whose GitHub client returns `login` for every access token.
    pub fn oauth2_service(&self, login: ExternalLogin) -> OAuth2Service {
        match &self.test_db {
            TestDb::Postgres(pool) => self.oauth2_service_for_pool(pool.clone(), login),
            TestDb::Sqlite(pool) => self.oauth2_service_for_pool(pool.clone(), login),
        }
    }

    fn oauth2_service_for_pool<DBP>(&self, pool: DBP, login: ExternalLogin) -> OAuth2Service
    where
        DBP: Pool + Clone + 'static,
        DbAccountRepo<DBP>: AccountRepo + 'static,
        DbPlanRepo<DBP>: PlanRepo + 'static,
        DbTokenRepo<DBP>: TokenRepo + 'static,
        DbOAuth2TokenRepo<DBP>: OAuth2TokenRepo + 'static,
        DbOAuth2WebflowStateRepo<DBP>: OAuth2WebflowStateRepo + 'static,
        DbAuditStagingRepo<DBP>: AuditStagingRepo + 'static,
    {
        let account_service = self.account_service_for_pool(pool.clone());
        let token_service = Arc::new(TokenService::new(
            Arc::new(DbTokenRepo::new(pool.clone())),
            account_service.clone(),
            self.test_registry_change_notifier(),
            test_decisions(pool.clone()),
        ));
        OAuth2Service::new(
            Arc::new(FixedLoginGithubClient { login }),
            account_service,
            token_service,
            Arc::new(DbOAuth2TokenRepo::new(pool.clone())),
            Arc::new(DbOAuth2WebflowStateRepo::new(pool)),
            &OAuth2Config {
                webflow_state_expiry: std::time::Duration::from_secs(600),
                cli_redirect: url::Url::parse("https://golem.cloud").unwrap(),
                allowed_redirect_domains: Vec::new(),
            },
        )
        .unwrap()
    }

    fn account_service_for_pool<DBP>(&self, pool: DBP) -> Arc<AccountService>
    where
        DBP: Pool + Clone + 'static,
        DbAccountRepo<DBP>: AccountRepo + 'static,
        DbPlanRepo<DBP>: PlanRepo + 'static,
        DbAuditStagingRepo<DBP>: AuditStagingRepo + 'static,
    {
        self.account_service_for(pool.clone(), test_decisions(pool))
    }

    /// The account service, with `decisions` as its decision step.
    pub fn account_service_with_decisions(&self, decisions: Decisions) -> Arc<AccountService> {
        match &self.test_db {
            TestDb::Postgres(pool) => self.account_service_for(pool.clone(), decisions),
            TestDb::Sqlite(pool) => self.account_service_for(pool.clone(), decisions),
        }
    }

    fn account_service_for<DBP>(&self, pool: DBP, decisions: Decisions) -> Arc<AccountService>
    where
        DBP: Pool + Clone + 'static,
        DbAccountRepo<DBP>: AccountRepo + 'static,
        DbPlanRepo<DBP>: PlanRepo + 'static,
    {
        Arc::new(AccountService::new(
            Arc::new(DbAccountRepo::new(pool.clone())),
            Arc::new(PlanService::new(Arc::new(DbPlanRepo::new(pool)))),
            golem_common::model::plan::PlanId(self.test_plan_id()),
            self.test_registry_change_notifier(),
            decisions,
        ))
    }

    pub async fn create_account(&self) -> AccountExtRevisionRecord {
        let account_id = new_repo_uuid();
        self.create_account_with_email(&format!("test-{account_id}@golem"))
            .await
    }

    pub async fn create_account_with_email(&self, email: &str) -> AccountExtRevisionRecord {
        let account_id = new_repo_uuid();
        self.account_repo
            .create(
                AccountRevisionRecord {
                    account_id,
                    revision_id: 0,
                    email: email.to_string(),
                    audit: DeletableRevisionAuditFields::new(account_id),
                    name: format!("Test Account {account_id}"),
                    plan_id: self.test_plan_id(),
                    roles: 0,
                },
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
                        account_id: AccountId(account_id),
                    })),
                ),
            )
            .await
            .unwrap()
    }

    pub async fn create_application(&self, owner_account_id: Uuid) -> ApplicationExtRevisionRecord {
        let user = self.create_account().await;

        let owner = self
            .account_repo
            .get_by_id(owner_account_id)
            .await
            .unwrap()
            .unwrap();
        let scoped = self
            .application_repo
            .create(
                owner_account_id,
                ApplicationRevisionRecord {
                    application_id: new_repo_uuid(),
                    revision_id: 0,
                    name: format!("app-name-{}", new_repo_uuid()),
                    audit: DeletableRevisionAuditFields::new(user.revision.account_id),
                },
            )
            .await
            .unwrap();
        application_ext(scoped, owner.revision.email)
    }

    pub async fn create_env(&self, parent_application_id: Uuid) -> EnvironmentExtRevisionRecord {
        let user = self.create_account().await;
        let app = self
            .application_repo
            .get_by_id(parent_application_id)
            .await
            .unwrap()
            .unwrap();
        let revision = EnvironmentRevisionRecord {
            environment_id: new_repo_uuid(),
            revision_id: 0,
            name: format!("env-{}", new_repo_uuid()),
            audit: DeletableRevisionAuditFields::new(user.revision.account_id),
            compatibility_check: true,
            tool_compatibility_mode: "structural-subtype".to_string(),
            version_check: true,
            security_overrides: true,
            hash: blake3::hash("test".as_bytes()).into(),
        };
        let scoped = self
            .environment_repo
            .create(
                parent_application_id,
                revision.clone(),
                test_environment_default_card_record(revision.environment_id),
            )
            .await
            .unwrap();
        environment_ext(scoped, app.revision.name, app.account_id, app.account_email)
    }
}

/// The registry's decision step, with its audit records stored in the test database.
pub fn test_decisions<DBP>(pool: DBP) -> Decisions
where
    DBP: Pool + 'static,
    DbAuditStagingRepo<DBP>: AuditStagingRepo + 'static,
{
    Decisions::new(
        "https://golem.test".parse().unwrap(),
        DecisionAudit::new(
            Arc::new(RegistryAuditSink::new(Arc::new(DbAuditStagingRepo::new(
                pool,
            )))),
            Duration::from_secs(5),
        ),
    )
}

/// The registry's decision step, with an audit sink that cannot store any record.
pub fn failing_decisions() -> Decisions {
    Decisions::new(
        "https://golem.test".parse().unwrap(),
        DecisionAudit::new(Arc::new(FailingAuditSink), Duration::from_secs(5)),
    )
}

struct FailingAuditSink;

/// The registry's decision step, with an audit sink that keeps its records in memory, so that a
/// test counts the records of one request.
pub fn recording_decisions() -> (Decisions, Arc<RecordingAuditSink>) {
    let sink = Arc::new(RecordingAuditSink::default());
    let decisions = Decisions::new(
        "https://golem.test".parse().unwrap(),
        DecisionAudit::new(sink.clone(), Duration::from_secs(5)),
    );
    (decisions, sink)
}

#[derive(Default)]
pub struct RecordingAuditSink {
    records: std::sync::Mutex<Vec<AuditRecord>>,
}

impl RecordingAuditSink {
    pub fn records(&self) -> Vec<AuditRecord> {
        self.records.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl AuditSink for RecordingAuditSink {
    async fn record(&self, record: AuditRecord) -> Result<(), AuditSinkError> {
        self.records.lock().unwrap().push(record);
        Ok(())
    }
}

#[async_trait::async_trait]
impl AuditSink for FailingAuditSink {
    async fn record(&self, _record: AuditRecord) -> Result<(), AuditSinkError> {
        Err(AuditSinkError::Unavailable(
            "the test sink stores nothing".to_string(),
        ))
    }
}

pub fn test_environment_default_card_record(environment_id: Uuid) -> CardRecord {
    CardRecord::creation(
        CardId::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        false,
        Some(CardManagedBy::EnvironmentDefault(
            CardManagedByEnvironmentDefault {
                environment_id: EnvironmentId(environment_id),
            },
        )),
    )
}

fn application_ext(
    scoped: ApplicationScopedExtRevisionRecord,
    account_email: String,
) -> ApplicationExtRevisionRecord {
    ApplicationExtRevisionRecord {
        account_id: scoped.account_id,
        account_email,
        entity_created_at: scoped.entity_created_at,
        revision: scoped.revision,
    }
}

fn environment_ext(
    scoped: EnvironmentScopedExtRevisionRecord,
    application_name: String,
    owner_account_id: Uuid,
    owner_account_email: String,
) -> EnvironmentExtRevisionRecord {
    EnvironmentExtRevisionRecord {
        application_id: scoped.application_id,
        application_name,
        restore_deadline: scoped.restore_deadline,
        revision: scoped.revision,
        owner_account_id,
        owner_account_email,
        current_deployment_revision: scoped.current_deployment_revision,
        current_deployment_deployment_revision: scoped.current_deployment_deployment_revision,
        current_deployment_deployment_version: scoped.current_deployment_deployment_version,
        current_deployment_deployment_hash: scoped.current_deployment_deployment_hash,
    }
}

/// A restore deadline that a test does not reach.
pub fn deadline_in_grace() -> SqlDateTime {
    SqlDateTime::now()
        .as_utc()
        .checked_add(golem_registry_service::config::DeletionConfig::default().grace_period)
        .unwrap()
        .into()
}

struct FixedLoginGithubClient {
    login: ExternalLogin,
}

#[async_trait::async_trait]
impl OAuth2GithubClient for FixedLoginGithubClient {
    async fn get_authorize_url(
        &self,
        _state: &golem_common::model::login::OAuth2WebflowStateId,
    ) -> String {
        String::new()
    }

    async fn exchange_code_for_token(
        &self,
        _code: &str,
        _state: &golem_common::model::login::OAuth2WebflowStateId,
    ) -> Result<String, OAuth2GithubClientError> {
        Ok(String::new())
    }

    async fn get_external_login(
        &self,
        _access_token: &str,
    ) -> Result<ExternalLogin, OAuth2GithubClientError> {
        Ok(self.login.clone())
    }
}
