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

//! The audit records of the worker service's decisions, as they wait in the registry's
//! staging table.

use golem_client::api::RegistryServiceClient;
use golem_common::model::OwnedAgentId;
use golem_common::model::authority::CatalogOperation;
use golem_common::model::component::ComponentDto;
use golem_common::model::environment::EnvironmentId;
use golem_common::{agent_key, data_value};
use golem_service_base::model::auth::audit::{AuditOutcome, AuditRecord};
use golem_test_framework::components::rdb::DbInfo;
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use pretty_assertions::assert_eq;
use sqlx::postgres::PgPoolOptions;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use test_r::{inherit_test_dep, test, timeout};
use uuid::Uuid;

inherit_test_dep!(EnvBasedTestDependencies);

/// A record that waits in the registry's staging table, with the account that the registry
/// stored for its target.
struct StagedRow {
    record: AuditRecord,
    target_account_id: Option<Uuid>,
}

/// The rows that wait in the registry's staging table for `operation` on a target in
/// `environment_id`.
async fn staged_rows(
    deps: &EnvBasedTestDependencies,
    environment_id: EnvironmentId,
    operation: CatalogOperation,
) -> anyhow::Result<Vec<StagedRow>> {
    let rows: Vec<(String, Option<Uuid>)> = match deps.rdb().info() {
        DbInfo::Sqlite(root) => {
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(
                    SqliteConnectOptions::new()
                        .filename(root.join("registry.db"))
                        .journal_mode(SqliteJournalMode::Wal),
                )
                .await?;
            sqlx::query_as(
                "SELECT record, target_account_id FROM audit_staging \
                 WHERE target_environment_id = $1 AND operation = $2",
            )
            .bind(environment_id.0)
            .bind(operation.name())
            .fetch_all(&pool)
            .await?
        }
        DbInfo::Postgres(postgres) => {
            let pool = PgPoolOptions::new()
                .max_connections(1)
                .connect_with(postgres.to_connect_options())
                .await?;
            sqlx::query_as(
                "SELECT record, target_account_id FROM golem_registry_service.audit_staging \
                 WHERE target_environment_id = $1 AND operation = $2",
            )
            .bind(environment_id.0)
            .bind(operation.name())
            .fetch_all(&pool)
            .await?
        }
        DbInfo::Mysql(_) => anyhow::bail!("registry service does not support MySQL"),
    };
    rows.into_iter()
        .map(|(record, target_account_id)| {
            Ok(StagedRow {
                record: serde_json::from_str(&record)?,
                target_account_id,
            })
        })
        .collect()
}

/// An agent of a new account in its own environment.
struct OwnedAgent {
    owner: TestUserContext<EnvBasedTestDependencies>,
    component: ComponentDto,
    agent_id: OwnedAgentId,
}

impl OwnedAgent {
    async fn new(deps: &EnvBasedTestDependencies, name: &str) -> anyhow::Result<Self> {
        let owner = deps.user().await?;
        let (_, env) = owner.app_and_env().await?;
        let component = owner
            .component(&env.id, "golem_it_agent_rpc_rust_release")
            .store()
            .await?;
        let agent_id = owner
            .start_agent(&component.id, agent_key!("RpcBlockingCounter", name))
            .await?;
        Ok(Self {
            owner,
            component,
            agent_id,
        })
    }
}

#[test]
#[timeout("6m")]
async fn an_allowed_oplog_read_waits_in_the_staging_table_with_its_token_and_grantors(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let OwnedAgent {
        owner, agent_id, ..
    } = OwnedAgent::new(deps, "audit-allowed").await?;
    let tokens = deps
        .registry_service()
        .client(&owner.token)
        .await
        .list_account_tokens(&owner.account_id.0)
        .await?;
    assert_eq!(tokens.values.len(), 1, "a new account has one token");

    owner.get_oplog_last_index(&agent_id).await?;

    let rows = staged_rows(
        deps,
        agent_id.environment_id,
        CatalogOperation::ReadAgentOplog,
    )
    .await?;

    // One record waits for the read.
    assert_eq!(rows.len(), 1);
    // The record names only the agent's environment; the registry stores its account.
    assert_eq!(rows[0].target_account_id, Some(owner.account_id.0));

    // The record allows the read through REST, names the account's token, the agent and its
    // environment, and the grants that allowed it.
    let record = &rows[0].record;
    assert_eq!(record.outcome, AuditOutcome::Allowed);
    assert_eq!(record.surface, "rest");
    assert_eq!(record.authenticated_by, Some(tokens.values[0].id));
    assert_eq!(
        record.parts[0].target.id,
        agent_id.agent_id.as_uuid().to_string()
    );
    assert_eq!(
        record.target_environment_id(),
        Some(agent_id.environment_id)
    );
    assert!(!record.grantors.is_empty(), "{record:?}");
    Ok(())
}

#[test]
#[timeout("6m")]
async fn a_read_with_the_bootstrap_token_names_that_token(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    // The admin of the test environment authenticates with the registry's bootstrap token.
    let admin = deps.admin().await;
    let (_, env) = admin.app_and_env().await?;
    let component = admin
        .component(&env.id, "golem_it_agent_rpc_rust_release")
        .store()
        .await?;
    let agent_id = admin
        .start_agent(
            &component.id,
            agent_key!("RpcBlockingCounter", "audit-bootstrap"),
        )
        .await?;
    let tokens = deps
        .registry_service()
        .client(&admin.token)
        .await
        .list_account_tokens(&admin.account_id.0)
        .await?;

    admin.get_oplog_last_index(&agent_id).await?;

    let rows = staged_rows(
        deps,
        agent_id.environment_id,
        CatalogOperation::ReadAgentOplog,
    )
    .await?;

    // One record allows the read and names a token of the admin account.
    assert_eq!(rows.len(), 1);
    let record = &rows[0].record;
    assert_eq!(record.outcome, AuditOutcome::Allowed);
    let token_id = record
        .authenticated_by
        .expect("the record names the token that authenticated the read");
    assert!(
        tokens.values.iter().any(|token| token.id == token_id),
        "{token_id:?} is not a token of the admin account: {tokens:?}"
    );
    Ok(())
}

#[test]
#[timeout("6m")]
async fn a_refused_oplog_read_waits_in_the_staging_table_with_the_real_target(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let OwnedAgent {
        owner, agent_id, ..
    } = OwnedAgent::new(deps, "audit-refused").await?;
    let stranger = deps.user().await?;

    let refused = stranger.get_oplog_last_index(&agent_id).await;
    let rows = staged_rows(
        deps,
        agent_id.environment_id,
        CatalogOperation::ReadAgentOplog,
    )
    .await?;

    // The stranger's read fails.
    assert!(refused.is_err(), "{refused:?}");

    // One record waits for the refusal.
    assert_eq!(rows.len(), 1);
    // The record names only the agent's environment; the registry stores its account.
    assert_eq!(rows[0].target_account_id, Some(owner.account_id.0));

    // The record refuses the read through REST and names the real agent and its environment,
    // with no grants.
    let record = &rows[0].record;
    assert!(record.outcome != AuditOutcome::Allowed, "{record:?}");
    assert_eq!(record.surface, "rest");
    assert_eq!(
        record.parts[0].target.id,
        agent_id.agent_id.as_uuid().to_string()
    );
    assert_eq!(
        record.target_environment_id(),
        Some(agent_id.environment_id)
    );
    assert!(record.grantors.is_empty());
    Ok(())
}

#[test]
#[timeout("6m")]
async fn a_refused_invoke_adds_no_oplog_entry_and_its_refusal_waits_in_the_staging_table(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let OwnedAgent {
        owner,
        component,
        agent_id,
    } = OwnedAgent::new(deps, "audit-invoke").await?;
    let before = owner.get_oplog_last_index(&agent_id).await?;
    let stranger = deps.user().await?;

    let refused = stranger
        .invoke_and_await_agent(
            &component,
            &agent_key!("RpcBlockingCounter", "audit-invoke"),
            "inc_by",
            data_value!(5u64),
        )
        .await;
    let after = owner.get_oplog_last_index(&agent_id).await?;
    let rows = staged_rows(deps, agent_id.environment_id, CatalogOperation::ListAgents).await?;

    // The stranger's invoke fails and adds no entry to the agent's oplog.
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(after, before);

    // The agent-type lookup refused the stranger before the invocation was decided, so its
    // record is the lookup's check.
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].record.outcome,
        AuditOutcome::Forbidden {
            missing_grant: None
        }
    );
    assert_eq!(rows[0].record.surface, "rest");
    assert_eq!(rows[0].target_account_id, Some(owner.account_id.0));
    Ok(())
}
