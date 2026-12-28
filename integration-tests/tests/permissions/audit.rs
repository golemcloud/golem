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

//! The audit records of the management operations (7.5 Rule 9; D5). `decide` and its audit
//! sink are the only producer of records: each management access writes one record, and a
//! management read or control whose record cannot be written fails with `503`
//! `AUDIT_UNAVAILABLE` and reads or changes nothing.
//!
//! The tests make each operation's request directly through the worker service's REST client,
//! as the CLI's command handlers do, and read the records in the registry's staging table.

use crate::audit_staging::{AuditStaging, StagedRow};
use golem_client::api::{
    AgentClient, AgentError, RegistryServiceClient, WorkerClient, WorkerError,
};
use golem_client::model::WorkersMetadataRequest;
use golem_common::agent_key;
use golem_common::base_model::api::error_code;
use golem_common::model::account::AccountId;
use golem_common::model::authority::CatalogOperation;
use golem_common::model::caller::{GolemSubject, Pair};
use golem_common::model::component::{AgentFilePermissions, CanonicalFilePath};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::{OwnedAgentId, ScanCursor};
use golem_service_base::model::auth::audit::{
    AuditOutcome, AuditPrincipal, AuditRecord, AuditResource,
};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use golem_test_framework::model::IFSEntry;
use integration_tests::api_error::assert_api_error;
use integration_tests::standalone_tool::{StandaloneToolCall, TOOL_NAME};
use pretty_assertions::assert_eq;
use reqwest::{Method, StatusCode};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::str::FromStr;
use test_r::{inherit_test_dep, test, timeout};
use uuid::Uuid;

inherit_test_dep!(EnvBasedTestDependencies);

const FILE: &str = "/foo.txt";
const AGENT_TYPE: &str = "FileReadWrite";

/// An agent with an initial file, owned by a new account in its own environment, so that the
/// staging table holds the records of its operations only.
struct FileAgent {
    owner: TestUserContext<EnvBasedTestDependencies>,
    agent_id: OwnedAgentId,
    staging: AuditStaging,
}

impl FileAgent {
    async fn new(deps: &EnvBasedTestDependencies, name: &str) -> anyhow::Result<Self> {
        let owner = deps.user().await?;
        let (_, env) = owner.app_and_env().await?;
        let component = owner
            .component(&env.id, "it_initial_file_system_release")
            .name("golem-it:initial-file-system")
            .unique()
            .with_files(
                AGENT_TYPE,
                &[IFSEntry {
                    source_path: PathBuf::from("initial-file-system/files/foo.txt"),
                    target_path: CanonicalFilePath::from_abs_str(FILE)
                        .map_err(anyhow::Error::msg)?,
                    permissions: AgentFilePermissions::ReadOnly,
                }],
            )
            .store()
            .await?;
        let agent_id = owner
            .start_agent(&component.id, agent_key!("FileReadWrite", name))
            .await?;
        Ok(Self {
            owner,
            agent_id,
            staging: AuditStaging::connect(deps).await?,
        })
    }

    /// The records that `action` adds to the staging table for the agent's environment.
    async fn records_of<T>(
        &self,
        action: impl AsyncFnOnce() -> T,
    ) -> anyhow::Result<(T, Vec<AuditRecord>)> {
        records_of(&self.staging, self.agent_id.environment_id, action).await
    }

    async fn client(
        &self,
        user: &TestUserContext<EnvBasedTestDependencies>,
    ) -> golem_client::api::WorkerClientLive {
        user.deps
            .worker_service()
            .worker_http_client(&user.token)
            .await
    }

    async fn read_metadata(
        &self,
        user: &TestUserContext<EnvBasedTestDependencies>,
    ) -> Result<(), golem_client::Error<WorkerError>> {
        self.client(user)
            .await
            .get_worker_metadata(
                &self.agent_id.environment_id.0,
                &self.agent_id.agent_id.0,
                None,
            )
            .await
            .map(|_| ())
    }

    async fn read_file(&self) -> Result<Vec<u8>, golem_client::Error<WorkerError>> {
        self.client(&self.owner)
            .await
            .get_file_content(
                &self.agent_id.environment_id.0,
                &self.agent_id.agent_id.0,
                FILE,
                None,
                None,
            )
            .await
            .map(|(bytes, _)| bytes.to_vec())
    }

    async fn read_oplog(&self) -> Result<usize, golem_client::Error<WorkerError>> {
        self.client(&self.owner)
            .await
            .get_oplog(
                &self.agent_id.environment_id.0,
                &self.agent_id.agent_id.0,
                Some(OplogIndex::INITIAL.as_u64()),
                100,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .map(|page| page.entries.len())
    }

    async fn simulate_crash(&self) -> Result<(), golem_client::Error<WorkerError>> {
        self.client(&self.owner)
            .await
            .simulate_crash(
                &self.agent_id.environment_id.0,
                &self.agent_id.agent_id.0,
                None,
            )
            .await
            .map(|_| ())
    }

    /// The IDs of the agents that a listing of the agent's type returns.
    async fn list(&self) -> Result<Vec<String>, golem_client::Error<AgentError>> {
        self.owner
            .deps
            .worker_service()
            .agent_http_client(&self.owner.token)
            .await
            .find_agents_metadata(
                &self.agent_id.environment_id.0,
                AGENT_TYPE,
                None,
                &WorkersMetadataRequest {
                    filter: None,
                    cursor: Some(ScanCursor::default()),
                    count: Some(10),
                    precise: Some(true),
                    page_scan: None,
                },
            )
            .await
            .map(|page| {
                page.workers
                    .into_iter()
                    .map(|agent| agent.agent_id.to_string())
                    .collect()
            })
    }

    async fn delete(&self) -> Result<(), golem_client::Error<WorkerError>> {
        self.client(&self.owner)
            .await
            .delete_worker(
                &self.agent_id.environment_id.0,
                &self.agent_id.agent_id.0,
                None,
            )
            .await
            .map(|_| ())
    }

    /// The account token that authenticates the owner's requests.
    async fn owner_token(&self) -> anyhow::Result<Uuid> {
        let tokens = self
            .owner
            .deps
            .registry_service()
            .client(&self.owner.token)
            .await
            .list_account_tokens(&self.owner.account_id.0)
            .await?;
        anyhow::ensure!(tokens.values.len() == 1, "a new account has one token");
        Ok(tokens.values[0].id.0)
    }
}

fn event_ids(rows: &[StagedRow]) -> BTreeSet<Uuid> {
    rows.iter().map(|row| row.record.event_id).collect()
}

/// The records that `action` adds to the staging table for `environment_id`.
async fn records_of<T>(
    staging: &AuditStaging,
    environment_id: EnvironmentId,
    action: impl AsyncFnOnce() -> T,
) -> anyhow::Result<(T, Vec<AuditRecord>)> {
    let before = event_ids(&staging.rows(environment_id).await?);
    let result = action().await;
    let added = staging
        .rows(environment_id)
        .await?
        .into_iter()
        .filter(|row| !before.contains(&row.record.event_id))
        .map(|row| row.record)
        .collect();
    Ok((result, added))
}

/// The subject of the principal's pair, which for an account names the account.
fn subject(principal: &AuditPrincipal) -> String {
    let pair = principal.pair.as_deref().expect("an account has a pair");
    Pair::from_str(pair).expect("a recorded pair").subject
}

fn account_subject(account_id: AccountId) -> String {
    GolemSubject::Account { account_id }.to_string()
}

/// The record's caller pair is the account, as the immediate and as the original caller, and the
/// account decided on its own authority.
fn assert_caller(record: &AuditRecord, account_id: AccountId) {
    let account = account_subject(account_id);
    assert_eq!(subject(&record.caller.immediate), account, "{record:?}");
    assert_eq!(subject(&record.caller.original), account, "{record:?}");
    assert_eq!(subject(&record.principal), account, "{record:?}");
}

/// The record's one part targets the agent.
fn assert_targets_agent(record: &AuditRecord, agent_id: &OwnedAgentId) {
    assert_eq!(record.parts.len(), 1, "{record:?}");
    assert_eq!(record.parts[0].target.kind, "agent");
    assert_eq!(
        record.parts[0].target.id,
        agent_id.agent_id.as_uuid().to_string()
    );
    assert_eq!(
        record.target_environment_id(),
        Some(agent_id.environment_id)
    );
}

#[test]
#[timeout("6m")]
async fn a_read_a_denied_read_a_control_and_a_file_read_each_write_one_record(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let agent = FileAgent::new(deps, "audit-one-record").await?;
    let token = agent.owner_token().await?;
    let stranger = deps.user().await?;

    let (read, read_records) = agent
        .records_of(|| agent.read_metadata(&agent.owner))
        .await?;
    let (denied, denied_records) = agent.records_of(|| agent.read_metadata(&stranger)).await?;
    let (file, file_records) = agent.records_of(|| agent.read_file()).await?;
    let (control, control_records) = agent.records_of(|| agent.simulate_crash()).await?;

    // Each access writes one record, and only one.
    read?;
    assert!(denied.is_err(), "{denied:?}");
    assert_eq!(file?, b"foo\n");
    control?;
    assert_eq!(read_records.len(), 1, "{read_records:?}");
    assert_eq!(denied_records.len(), 1, "{denied_records:?}");
    assert_eq!(file_records.len(), 1, "{file_records:?}");
    assert_eq!(control_records.len(), 1, "{control_records:?}");

    // An allowed read names the caller's pair, the operation, the agent, the outcome, the token
    // that authenticated it and the cards that allowed it.
    let read = &read_records[0];
    assert_eq!(read.operation, CatalogOperation::ViewAgent.name());
    assert_eq!(read.outcome, AuditOutcome::Allowed);
    assert_caller(read, agent.owner.account_id);
    assert_targets_agent(read, &agent.agent_id);
    assert_eq!(read.authenticated_by.map(|id| id.0), Some(token));
    assert!(!read.grantors.is_empty(), "{read:?}");

    // A denied read names the stranger and the real agent, with no grantors.
    let denied = &denied_records[0];
    assert_eq!(denied.operation, CatalogOperation::ViewAgent.name());
    assert!(denied.outcome != AuditOutcome::Allowed, "{denied:?}");
    assert_caller(denied, stranger.account_id);
    assert_targets_agent(denied, &agent.agent_id);
    assert!(denied.grantors.is_empty(), "{denied:?}");

    // A file read names the reader and the path.
    let file = &file_records[0];
    assert_eq!(file.operation, CatalogOperation::ReadFile.name());
    assert_eq!(file.outcome, AuditOutcome::Allowed);
    assert_caller(file, agent.owner.account_id);
    assert_targets_agent(file, &agent.agent_id);
    assert_eq!(
        file.parts[0].resource,
        AuditResource::Path {
            path: FILE.to_string()
        }
    );

    // A control names its own operation.
    let control = &control_records[0];
    assert_eq!(control.operation, CatalogOperation::SimulateCrash.name());
    assert_eq!(control.outcome, AuditOutcome::Allowed);
    assert_caller(control, agent.owner.account_id);
    assert_targets_agent(control, &agent.agent_id);
    assert_eq!(control.authenticated_by.map(|id| id.0), Some(token));
    Ok(())
}

#[test]
#[timeout("6m")]
async fn a_control_whose_record_cannot_be_written_fails_and_changes_nothing(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    // A delete is the control: its effect, an agent that no longer exists, is visible at once.
    let agent = FileAgent::new(deps, "audit-control-refused").await?;
    let last_index_before = agent.owner.get_oplog_last_index(&agent.agent_id).await?;

    agent.staging.refuse(agent.agent_id.environment_id).await?;
    let refused = agent.delete().await;
    agent.staging.accept(agent.agent_id.environment_id).await?;

    // The delete fails as retryable, and the agent keeps its existence and its oplog.
    assert_api_error(&refused, 503, error_code::AUDIT_UNAVAILABLE);
    assert!(
        agent
            .owner
            .get_worker_metadata_opt(&agent.agent_id)
            .await?
            .is_some(),
        "the refused delete left the agent"
    );
    assert_eq!(
        agent.owner.get_oplog_last_index(&agent.agent_id).await?,
        last_index_before,
        "the refused delete added no oplog entry"
    );

    // With the sink back, the same delete removes the agent.
    agent.delete().await?;
    assert!(
        agent
            .owner
            .get_worker_metadata_opt(&agent.agent_id)
            .await?
            .is_none(),
        "the accepted delete removed the agent"
    );
    Ok(())
}

/// Another caller's denied read of a standalone invocation writes one record on the invocation
/// that its tool owns. The starter's read is allowed and writes none. A request that names the
/// owner by agent ID decides nothing, so it writes none for either caller.
#[test]
#[timeout("6m")]
async fn a_denied_standalone_tool_read_writes_one_record(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let call = StandaloneToolCall::start(deps).await?;
    let staging = AuditStaging::connect(deps).await?;
    let environment_id = call.env().id;
    let get = format!("invocations/{}", call.invocation_id());
    let delete = format!("agents/{}", call.owner());

    let (denied, denied_records) = records_of(&staging, environment_id, || {
        call.rest(&call.other.token, Method::GET, &get)
    })
    .await?;
    let (read, read_records) = records_of(&staging, environment_id, || {
        call.rest(&call.starter.token, Method::GET, &get)
    })
    .await?;
    let (other_delete, other_delete_records) = records_of(&staging, environment_id, || {
        call.rest(&call.other.token, Method::DELETE, &delete)
    })
    .await?;
    let (starter_delete, starter_delete_records) = records_of(&staging, environment_id, || {
        call.rest(&call.starter.token, Method::DELETE, &delete)
    })
    .await?;

    assert_eq!(denied?.0, StatusCode::NOT_FOUND);
    assert_eq!(read?.0, StatusCode::OK);
    assert_eq!(other_delete?.0, StatusCode::NOT_FOUND);
    assert_eq!(starter_delete?.0, StatusCode::BAD_REQUEST);

    // Only the denied read writes a record.
    assert_eq!(denied_records.len(), 1, "{denied_records:?}");
    assert!(read_records.is_empty(), "{read_records:?}");
    assert!(other_delete_records.is_empty(), "{other_delete_records:?}");
    assert!(
        starter_delete_records.is_empty(),
        "{starter_delete_records:?}"
    );

    // The denial names the other caller and the invocation, with the tool as its owner.
    let denied = &denied_records[0];
    assert_eq!(denied.operation, CatalogOperation::ReadInvocation.name());
    assert!(denied.outcome != AuditOutcome::Allowed, "{denied:?}");
    assert_caller(denied, call.other.account_id);
    assert_eq!(denied.parts.len(), 1, "{denied:?}");
    let target = &denied.parts[0].target;
    assert_eq!(
        (target.kind.as_str(), target.id.clone()),
        ("invocation", call.invocation_id().id().to_string())
    );
    let owner = target.owner.as_deref().expect("an invocation has an owner");
    assert_eq!(
        (owner.kind.as_str(), owner.id.as_str()),
        ("tool", TOOL_NAME)
    );
    assert_eq!(denied.target_environment_id(), Some(environment_id));
    Ok(())
}

#[test]
#[timeout("6m")]
async fn a_management_read_whose_record_cannot_be_written_fails_with_503_and_no_data(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let agent = FileAgent::new(deps, "audit-read-refused").await?;

    agent.staging.refuse(agent.agent_id.environment_id).await?;
    let oplog = agent.read_oplog().await;
    let file = agent.read_file().await;
    let listing = agent.list().await;
    agent.staging.accept(agent.agent_id.environment_id).await?;

    // No read returns data, and each answers the retryable 503.
    assert_api_error(&oplog, 503, error_code::AUDIT_UNAVAILABLE);
    assert_api_error(&file, 503, error_code::AUDIT_UNAVAILABLE);
    assert_api_error(&listing, 503, error_code::AUDIT_UNAVAILABLE);

    // With the sink back, the same reads return their data.
    assert!(agent.read_oplog().await? > 0);
    assert_eq!(agent.read_file().await?, b"foo\n");
    assert_eq!(
        agent.list().await?,
        vec![agent.agent_id.agent_id.to_string()]
    );
    Ok(())
}
