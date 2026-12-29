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

use crate::api::make_open_api_service;
use crate::bootstrap::Services;
use crate::config::{ComponentCompilationConfig, LoginConfig, RegistryServiceConfig};
use crate::services::application::ApplicationError;
use crate::services::deployment::DeploymentError;
use crate::services::environment::EnvironmentError;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::application::{ApplicationCreation, ApplicationName};
use golem_common::model::card::EffectiveSurface;
use golem_common::model::environment::{EnvironmentCreation, EnvironmentId, EnvironmentName};
use golem_schema::Empty;
use golem_service_base::config::BlobStorageConfig;
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use golem_service_support::config::{DbConfig, DbSqliteConfig};
use poem::http::StatusCode;
use poem::test::TestClient;
use serde_json::{Value, json};
use test_r::{test, timeout};
use tokio::task::JoinSet;

struct Fixture {
    services: Services,
    environment_id: EnvironmentId,
    bearer: String,
    account_email: String,
    _tasks: JoinSet<anyhow::Result<()>>,
    directory: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let db = DbSqliteConfig {
        database: directory
            .path()
            .join("registry.db")
            .to_string_lossy()
            .into(),
        max_connections: 4,
        foreign_keys: true,
    };
    let config = RegistryServiceConfig {
        db: DbConfig::Sqlite(db),
        login: LoginConfig::Disabled(Empty {}),
        blob_storage: BlobStorageConfig::default_in_memory(),
        component_compilation: ComponentCompilationConfig::Disabled(Empty {}),
        ..Default::default()
    };
    let root = &config.initial_accounts["root"];
    let mut tasks = JoinSet::new();
    let services = Services::new_without_component_builtins(&config, &mut tasks)
        .await
        .unwrap();
    let auth = AuthCtx::system();
    let app = services
        .application_service
        .create(
            root.id,
            ApplicationCreation {
                name: ApplicationName("tool-middleware-lookup".into()),
            },
            &auth,
        )
        .await
        .unwrap();
    let env = services
        .environment_service
        .create(
            app.id,
            EnvironmentCreation {
                name: EnvironmentName("test".into()),
                compatibility_check: false,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
            &auth,
        )
        .await
        .unwrap();
    Fixture {
        services,
        environment_id: env.id,
        bearer: format!("Bearer {}", root.token.as_ref().unwrap().secret()),
        account_email: root.email.as_str().to_string(),
        _tasks: tasks,
        directory,
    }
}

impl Fixture {
    /// The registry's database, beside the registry's own connections.
    async fn database(&self) -> sqlx::SqlitePool {
        sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!(
                "sqlite://{}",
                self.directory.path().join("registry.db").display()
            ))
            .await
            .unwrap()
    }

    /// The operations of the audit records that the registry wrote since the last call, sorted.
    async fn take_audit_operations(&self) -> Vec<String> {
        let database = self.database().await;
        let mut operations: Vec<String> = sqlx::query_scalar("SELECT operation FROM audit_staging")
            .fetch_all(&database)
            .await
            .unwrap();
        sqlx::query("DELETE FROM audit_staging")
            .execute(&database)
            .await
            .unwrap();
        database.close().await;
        operations.sort();
        operations
    }

    /// Removes the table of the registry's audit sink, so that no audit record can be written.
    async fn break_audit(&self) {
        let database = self.database().await;
        sqlx::query("DROP TABLE audit_staging")
            .execute(&database)
            .await
            .unwrap();
        database.close().await;
    }
}

/// Deploys the empty environment through the REST API and returns (revision, currentRevision).
async fn deploy_empty_environment(
    api: &TestClient<impl poem::Endpoint>,
    fixture: &Fixture,
) -> (u64, Value) {
    let plan = api
        .get(format!("/v1/envs/{}/plan", fixture.environment_id))
        .header("Authorization", &fixture.bearer)
        .send()
        .await;
    plan.assert_status_is_ok();
    let plan: Value = plan.0.into_body().into_json().await.unwrap();
    let deployment = api
        .post(format!("/v1/envs/{}/deployments", fixture.environment_id))
        .header("Authorization", &fixture.bearer)
        .body_json(&json!({
            "expectedDeploymentHash": plan["deploymentHash"],
            "version": "0.0.1",
            "agentSecretDefaults": [],
            "quotaResourceDefaults": [],
            "retryPolicyDefaults": []
        }))
        .send()
        .await;
    deployment.assert_status_is_ok();
    let deployment: Value = deployment.0.into_body().into_json().await.unwrap();
    (
        deployment["revision"].as_u64().unwrap(),
        deployment["currentRevision"].clone(),
    )
}

#[test]
#[timeout("120s")]
async fn unknown_tool_middleware_name_is_a_client_error_and_the_registry_keeps_serving() {
    let fixture = fixture().await;
    let api = TestClient::new(make_open_api_service(&fixture.services));
    let (revision, _) = deploy_empty_environment(&api, &fixture).await;
    let base = format!(
        "/v1/envs/{}/deployments/{revision}/tool-middlewares",
        fixture.environment_id
    );

    // A name that breaks the tool-name rules. 400 once the name type checks itself, 404 before.
    let invalid = api
        .get(format!("{base}/Audit_Log"))
        .header("Authorization", &fixture.bearer)
        .send()
        .await;
    assert!(
        invalid.0.status().is_client_error(),
        "unexpected status {}",
        invalid.0.status()
    );

    // A valid name that the deployment does not hold.
    let absent = api
        .get(format!("{base}/audit-log"))
        .header("Authorization", &fixture.bearer)
        .send()
        .await;
    absent.assert_status(StatusCode::NOT_FOUND);
    absent
        .assert_json(json!({
            "code": "TOOL_NOT_FOUND",
            "error": "Tool middleware audit-log not found"
        }))
        .await;

    // The registry still answers.
    let list = api
        .get(&base)
        .header("Authorization", &fixture.bearer)
        .send()
        .await;
    list.assert_status_is_ok();
    list.assert_json(json!({ "values": [] })).await;
}

/// A request reads its parent account or environment behind today's view check, without a
/// decision: it writes the records of its own decisions only. When no audit record can be
/// written, a listing of tokens or of deletion holds answers 503, not "account not found", and an
/// empty listing of agent secrets, which decides nothing, still answers.
#[test]
#[timeout("120s")]
async fn a_parent_read_writes_no_audit_record() {
    let fixture = fixture().await;
    let api = TestClient::new(make_open_api_service(&fixture.services));
    let account_id = RegistryServiceConfig::default().initial_accounts["root"].id;
    let account = format!("/v1/accounts/{account_id}");
    let tokens = format!("/v1/accounts/{account_id}/tokens");
    let holds = format!("/v1/accounts/{account_id}/deletion-holds");
    let application_id = fixture
        .services
        .environment_service
        .get_unchecked(fixture.environment_id)
        .await
        .unwrap()
        .application_id;
    let application = format!("/v1/apps/{application_id}");
    let environment = format!("/v1/envs/{}", fixture.environment_id);
    let secrets = format!("/v1/envs/{}/agent-secrets", fixture.environment_id);
    fixture.take_audit_operations().await;

    for (path, operations) in [
        (&account, vec!["view-account"]),
        (&tokens, vec!["list-api-tokens"]),
        (&holds, vec!["list-account-deletion-holds"]),
        (&application, vec!["view-application"]),
        (&environment, vec!["view-environment"]),
        (&secrets, vec![]),
    ] {
        api.get(path)
            .header("Authorization", &fixture.bearer)
            .send()
            .await
            .assert_status_is_ok();
        assert_eq!(fixture.take_audit_operations().await, operations, "{path}");
    }

    fixture.break_audit().await;
    for (path, status) in [
        (&tokens, StatusCode::SERVICE_UNAVAILABLE),
        (&holds, StatusCode::SERVICE_UNAVAILABLE),
        (&environment, StatusCode::SERVICE_UNAVAILABLE),
        (&secrets, StatusCode::OK),
    ] {
        let response = api
            .get(path)
            .header("Authorization", &fixture.bearer)
            .send()
            .await;
        assert_eq!(response.0.status(), status, "{path}");
    }
}

/// A read by name of an application or an environment that does not exist makes no decision, and
/// its parent's read answers: a caller that may not see the parent finds no parent, as it does
/// for a name that exists, so it does not learn that the name is free, and a caller that may see
/// the parent finds no row of that name. A read of a name that exists makes a decision.
#[test]
#[timeout("120s")]
async fn a_read_of_a_missing_name_answers_as_its_parent_and_writes_no_audit_record() {
    let fixture = fixture().await;
    let root = RegistryServiceConfig::default().initial_accounts["root"].clone();
    let owner = fixture
        .services
        .auth_service
        .authenticate_token(root.token.unwrap())
        .await
        .unwrap();
    let stranger = AuthCtx::agent_with_effective_surface(
        AccountId::new(),
        AccountEmail::new("stranger@test.invalid"),
        EffectiveSurface::default(),
    );
    let applications = &fixture.services.application_service;
    let environments = &fixture.services.environment_service;
    let environment = environments
        .get_unchecked(fixture.environment_id)
        .await
        .unwrap();
    let application_id = environment.application_id;
    let missing_application = ApplicationName("missing".into());
    let missing_environment = EnvironmentName("missing".into());
    fixture.take_audit_operations().await;

    assert!(matches!(
        applications
            .get_in_account(root.id, &missing_application, &stranger)
            .await,
        Err(ApplicationError::ParentAccountNotFound(id)) if id == root.id
    ));
    assert!(matches!(
        applications
            .get_in_account(root.id, &missing_application, &owner)
            .await,
        Err(ApplicationError::ApplicationByNameNotFound(name)) if name == missing_application
    ));
    assert!(matches!(
        environments
            .get_in_application(application_id, &missing_environment, &stranger)
            .await,
        Err(EnvironmentError::ParentApplicationNotFound(id)) if id == application_id
    ));
    assert!(matches!(
        environments
            .get_in_application(application_id, &missing_environment, &owner)
            .await,
        Err(EnvironmentError::EnvironmentByNameNotFound(name)) if name == missing_environment
    ));
    assert_eq!(fixture.take_audit_operations().await, Vec::<String>::new());

    assert!(matches!(
        applications
            .get_in_account(root.id, &environment.application_name, &stranger)
            .await,
        Err(ApplicationError::ParentAccountNotFound(id)) if id == root.id
    ));
    assert!(matches!(
        environments
            .get_in_application(application_id, &environment.name, &stranger)
            .await,
        Err(EnvironmentError::ParentApplicationNotFound(id)) if id == application_id
    ));
    assert_eq!(
        fixture.take_audit_operations().await,
        vec!["view-application", "view-environment"]
    );
}

/// A read of one target that does not exist answers "not found" to a caller that may read it,
/// and writes no audit record, because it reads nothing. So it answers "not found" also when no
/// audit record can be written. This holds for a missing deployment, a missing row in a
/// deployment that exists, and a missing name in an environment or an account.
#[test]
#[timeout("120s")]
async fn a_read_of_a_missing_target_writes_no_audit_record() {
    let fixture = fixture().await;
    let api = TestClient::new(make_open_api_service(&fixture.services));
    let account_id = RegistryServiceConfig::default().initial_accounts["root"].id;
    let environment = fixture.environment_id;
    let (deployment, _) = deploy_empty_environment(&api, &fixture).await;
    let missing = deployment + 100;

    let mut paths = vec![
        format!("/v1/envs/{environment}/components/missing"),
        format!("/v1/envs/{environment}/http-api-deployments/missing.example.com"),
        format!("/v1/envs/{environment}/mcp-deployments/missing.example.com"),
        format!("/v1/envs/{environment}/retry-policies/missing"),
        format!("/v1/envs/{environment}/security-schemes/missing"),
        format!("/v1/envs/{environment}/resources/missing"),
        format!("/v1/envs/{environment}/domain-registrations/missing.example.com"),
        format!("/v1/accounts/{account_id}/permission-shares/missing"),
        format!("/v1/envs/{environment}/deployments/{missing}/summary"),
    ];
    for revision in [deployment, missing] {
        for row in [
            "agent-types/Missing",
            "tools/missing",
            "components/missing",
            "http-api-deployments/missing.example.com",
            "mcp-deployments/missing.example.com",
            "mcp-imports/0/tools",
        ] {
            paths.push(format!(
                "/v1/envs/{environment}/deployments/{revision}/{row}"
            ));
        }
    }
    for listing in [
        "agent-types",
        "tools",
        "tool-middlewares",
        "components",
        "http-api-deployments",
        "mcp-deployments",
    ] {
        paths.push(format!(
            "/v1/envs/{environment}/deployments/{missing}/{listing}"
        ));
    }
    fixture.take_audit_operations().await;

    for path in &paths {
        let response = api
            .get(path)
            .header("Authorization", &fixture.bearer)
            .send()
            .await;
        assert_eq!(response.0.status(), StatusCode::NOT_FOUND, "{path}");
        assert_eq!(
            fixture.take_audit_operations().await,
            Vec::<String>::new(),
            "{path}"
        );
    }

    let share = api
        .get(format!(
            "/v1/accounts/{account_id}/permission-shares/missing"
        ))
        .header("Authorization", &fixture.bearer)
        .send()
        .await;
    let share: Value = share.0.into_body().into_json().await.unwrap();
    assert_eq!(
        share["error"],
        "Permission share for name missing not found"
    );

    fixture.break_audit().await;
    for path in &paths {
        let response = api
            .get(path)
            .header("Authorization", &fixture.bearer)
            .send()
            .await;
        assert_eq!(response.0.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

/// A read inside a deployment looks the deployment up before the read's own check, as today's
/// code does. A caller who may view the deployments of an environment, but not its agent types,
/// gets "deployment not found" for a missing deployment, and the refusal of the agent types for
/// a deployment that exists.
#[test]
#[timeout("120s")]
async fn a_missing_deployment_is_not_found_before_the_refusal_of_the_read() {
    use golem_common::model::agent::AgentTypeName;
    use golem_common::model::card::parse_permission;
    use golem_common::model::card::recipient::RecipientPattern;
    use golem_common::model::deployment::DeploymentRevision;

    let fixture = fixture().await;
    let api = TestClient::new(make_open_api_service(&fixture.services));
    let (deployment, _) = deploy_empty_environment(&api, &fixture).await;
    let email = AccountEmail::new("bob@test.invalid");
    let grants = [
        "environment(initial@user/tool-middleware-lookup/test) @ bob@test.invalid : view : *",
        "environment(initial@user/tool-middleware-lookup/test) @ bob@test.invalid : view-deployment : *",
    ]
    .map(|grant| parse_permission(grant).unwrap());
    let bob = AuthCtx::agent_with_effective_surface(
        AccountId::new(),
        email.clone(),
        EffectiveSurface::from_grants(
            &grants,
            &[],
            &[],
            &[],
            &RecipientPattern::Account { account: email },
        )
        .unwrap(),
    );
    let read = async |revision: u64| {
        fixture
            .services
            .deployment_service
            .get_deployment_agent_type(
                fixture.environment_id,
                DeploymentRevision::new(revision).unwrap(),
                &AgentTypeName("Missing".into()),
                &bob,
            )
            .await
    };

    let missing = read(deployment + 100).await;
    assert!(
        matches!(missing, Err(DeploymentError::DeploymentNotFound(_))),
        "{missing:?}"
    );
    let existing = read(deployment).await;
    assert!(
        matches!(
            existing,
            Err(DeploymentError::Unauthorized(
                AuthorizationError::PermissionNotAllowed(_)
            ))
        ),
        "{existing:?}"
    );
}

/// The deployment plan and the summary of a deployment take today's checks: the environment's
/// view and `view-deployment-plan`, without `view-deployment`. A caller with exactly these two
/// grants reads both, and a caller without `view-deployment-plan` gets a 403 for both.
#[test]
#[timeout("120s")]
async fn the_plan_and_the_summary_take_the_view_and_the_deployment_plan_view() {
    use golem_common::model::card::parse_permission;
    use golem_common::model::card::recipient::RecipientPattern;
    use golem_common::model::deployment::DeploymentRevision;

    let fixture = fixture().await;
    let api = TestClient::new(make_open_api_service(&fixture.services));
    let (deployment, _) = deploy_empty_environment(&api, &fixture).await;
    let deployment = DeploymentRevision::new(deployment).unwrap();
    let caller = |grants: &[&str]| {
        let email = AccountEmail::new("bob@test.invalid");
        let grants: Vec<_> = grants
            .iter()
            .map(|grant| parse_permission(grant).unwrap())
            .collect();
        AuthCtx::agent_with_effective_surface(
            AccountId::new(),
            email.clone(),
            EffectiveSurface::from_grants(
                &grants,
                &[],
                &[],
                &[],
                &RecipientPattern::Account { account: email },
            )
            .unwrap(),
        )
    };
    let view =
        "environment(initial@user/tool-middleware-lookup/test) @ bob@test.invalid : view : *";
    let plan_view = "environment(initial@user/tool-middleware-lookup/test) @ bob@test.invalid : view-deployment-plan : *";
    let planner = caller(&[view, plan_view]);
    let viewer = caller(&[view]);
    let deployments = &fixture.services.deployment_service;

    deployments
        .get_current_deployment_plan(fixture.environment_id, &planner)
        .await
        .unwrap();
    deployments
        .get_deployment_summary(fixture.environment_id, deployment, &planner)
        .await
        .unwrap();

    let plan = deployments
        .get_current_deployment_plan(fixture.environment_id, &viewer)
        .await;
    assert!(
        matches!(
            plan,
            Err(DeploymentError::Unauthorized(
                AuthorizationError::PermissionNotAllowed(_)
            ))
        ),
        "{plan:?}"
    );
    let summary = deployments
        .get_deployment_summary(fixture.environment_id, deployment, &viewer)
        .await;
    assert!(
        matches!(
            summary,
            Err(DeploymentError::Unauthorized(
                AuthorizationError::PermissionNotAllowed(_)
            ))
        ),
        "{summary:?}"
    );
}

/// A read of a deployment loads the deployment's data only after its decision allows the read.
/// With the table of the deployment's MCP imports gone, so that loading the summary or the tool
/// state fails, a caller that the checks refuse still gets its refusal, and the owner gets the
/// failure of the load.
#[test]
#[timeout("120s")]
async fn a_refused_deployment_read_answers_before_the_deployment_data_loads() {
    use golem_common::model::card::parse_permission;
    use golem_common::model::card::recipient::RecipientPattern;
    use golem_common::model::deployment::DeploymentRevision;

    let fixture = fixture().await;
    let api = TestClient::new(make_open_api_service(&fixture.services));
    let (deployment, _) = deploy_empty_environment(&api, &fixture).await;
    let deployment = DeploymentRevision::new(deployment).unwrap();
    let root = RegistryServiceConfig::default().initial_accounts["root"].clone();
    let owner = fixture
        .services
        .auth_service
        .authenticate_token(root.token.unwrap())
        .await
        .unwrap();
    let email = AccountEmail::new("bob@test.invalid");
    let grants = [
        "environment(initial@user/tool-middleware-lookup/test) @ bob@test.invalid : view : *",
        "environment(initial@user/tool-middleware-lookup/test) @ bob@test.invalid : view-deployment : *",
    ]
    .map(|grant| parse_permission(grant).unwrap());
    let bob = AuthCtx::agent_with_effective_surface(
        AccountId::new(),
        email.clone(),
        EffectiveSurface::from_grants(
            &grants,
            &[],
            &[],
            &[],
            &RecipientPattern::Account { account: email },
        )
        .unwrap(),
    );
    let deployments = &fixture.services.deployment_service;
    let database = fixture.database().await;
    sqlx::query("DROP TABLE deployment_mcp_imports")
        .execute(&database)
        .await
        .unwrap();
    database.close().await;

    fn refused<T>(result: &Result<T, DeploymentError>) -> bool {
        matches!(
            result,
            Err(DeploymentError::Unauthorized(
                AuthorizationError::PermissionNotAllowed(_)
            ))
        )
    }
    let summary = deployments
        .get_deployment_summary(fixture.environment_id, deployment, &bob)
        .await;
    assert!(refused(&summary), "{summary:?}");
    let middlewares = deployments
        .list_deployment_registered_tool_middlewares(fixture.environment_id, deployment, &bob)
        .await;
    assert!(refused(&middlewares), "{middlewares:?}");

    let summary = deployments
        .get_deployment_summary(fixture.environment_id, deployment, &owner)
        .await;
    assert!(
        summary.is_err() && !refused(&summary),
        "the owner's read loads the summary: {summary:?}"
    );
    let middlewares = deployments
        .list_deployment_registered_tool_middlewares(fixture.environment_id, deployment, &owner)
        .await;
    assert!(
        middlewares.is_err() && !refused(&middlewares),
        "the owner's read loads the tool state: {middlewares:?}"
    );
}

/// The worker service asks the registry over gRPC whether a caller may view an environment. The
/// registry answers with today's check and makes no decision: the answer writes no record, and
/// it does not change when no audit record can be written.
#[test]
#[timeout("120s")]
async fn the_environment_check_for_the_worker_service_writes_no_audit_record() {
    let fixture = fixture().await;
    let root = RegistryServiceConfig::default().initial_accounts["root"].clone();
    let owner = fixture
        .services
        .auth_service
        .authenticate_token(root.token.unwrap())
        .await
        .unwrap();
    let stranger = AuthCtx::agent_with_effective_surface(
        AccountId::new(),
        AccountEmail::new("stranger@test.invalid"),
        EffectiveSurface::default(),
    );
    let deployments = &fixture.services.deployment_service;
    let answers = async || {
        deployments
            .authorize_environment(fixture.environment_id, &owner)
            .await
            .unwrap();
        assert!(matches!(
            deployments
                .authorize_environment(fixture.environment_id, &stranger)
                .await,
            Err(DeploymentError::Unauthorized(
                AuthorizationError::PermissionNotAllowed(_)
            ))
        ));
    };
    fixture.take_audit_operations().await;

    answers().await;
    assert_eq!(fixture.take_audit_operations().await, Vec::<String>::new());

    fixture.break_audit().await;
    answers().await;
}

/// An account that holds the card inspection of another account, as a permission share gives
/// it, lists the cards of that account. The listing is one decision with one audit record.
#[test]
#[timeout("120s")]
async fn a_listing_of_the_cards_of_another_account_writes_one_audit_record() {
    use crate::services::card::AccountCardFilter;
    use golem_common::model::card::owner::AccountOwnerPattern;
    use golem_common::model::card::recipient::RecipientPattern;
    use golem_common::model::card::{
        CardResourcePattern, CardVerb, ClassPermissionPattern, PermissionPattern,
    };

    let fixture = fixture().await;
    let root = RegistryServiceConfig::default().initial_accounts["root"].clone();
    let email = AccountEmail::new("bob@test.invalid");
    let recipient = RecipientPattern::Account {
        account: email.clone(),
    };
    let inspect = PermissionPattern::Card(ClassPermissionPattern {
        verb: Some(CardVerb::Inspect),
        owner: AccountOwnerPattern::Account {
            account: root.email.clone(),
        },
        recipient: recipient.clone(),
        resource: CardResourcePattern::Any,
    });
    let bob = AuthCtx::agent_with_effective_surface(
        AccountId::new(),
        email,
        EffectiveSurface::from_grants(&[inspect], &[], &[], &[], &recipient).unwrap(),
    );
    fixture.take_audit_operations().await;

    let cards = fixture
        .services
        .card_service
        .list_account_cards(
            root.id,
            AccountCardFilter {
                root: true,
                permission_share: false,
                environment_default: false,
                agent_initial: false,
            },
            &bob,
        )
        .await
        .unwrap();

    assert_eq!(cards.len(), 1);
    assert_eq!(
        fixture.take_audit_operations().await,
        ["list-account-cards"]
    );
}

async fn body_text(response: poem::test::TestResponse) -> String {
    response.0.into_body().into_string().await.unwrap()
}

#[test]
#[timeout("120s")]
async fn requests_with_invalid_tool_names_are_refused_with_bad_request() {
    const TOOL_RULE: &str = "Tool name must start with a lowercase ASCII letter (a-z), but got 'R'";
    const MIDDLEWARE_RULE: &str =
        "Tool middleware name must start with a lowercase ASCII letter (a-z), but got 'A'";

    let fixture = fixture().await;
    let api = TestClient::new(make_open_api_service(&fixture.services));
    let (revision, current_revision) = deploy_empty_environment(&api, &fixture).await;
    let env = fixture.environment_id;

    let refused = |response: poem::test::TestResponse, rule: &'static str| async move {
        response.assert_status(StatusCode::BAD_REQUEST);
        let text = body_text(response).await;
        assert!(
            text.contains(rule),
            "body {text:?} does not contain {rule:?}"
        );
    };

    refused(
        api.get(format!(
            "/v1/envs/{env}/deployments/{revision}/tool-middlewares/Audit_Log"
        ))
        .header("Authorization", &fixture.bearer)
        .send()
        .await,
        MIDDLEWARE_RULE,
    )
    .await;
    refused(
        api.get(format!(
            "/v1/envs/{env}/deployments/{revision}/tools/Report_v2"
        ))
        .header("Authorization", &fixture.bearer)
        .send()
        .await,
        TOOL_RULE,
    )
    .await;

    let plan = api
        .get(format!("/v1/envs/{env}/plan"))
        .header("Authorization", &fixture.bearer)
        .send()
        .await;
    plan.assert_status_is_ok();
    let plan: Value = plan.0.into_body().into_json().await.unwrap();
    let deploy_body = |extra: Value| {
        let mut body = json!({
            "currentRevision": current_revision,
            "expectedDeploymentHash": plan["deploymentHash"],
            "version": "0.0.2",
            "agentSecretDefaults": [],
            "quotaResourceDefaults": [],
            "retryPolicyDefaults": []
        });
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        body
    };
    for (extra, rule) in [
        (json!({ "publishTools": ["Report/v2"] }), TOOL_RULE),
        (
            json!({ "publishToolMiddlewares": ["Audit_Log"] }),
            MIDDLEWARE_RULE,
        ),
        (
            json!({ "universalToolMiddlewares": [{ "name": "Audit_Log", "parameters": {} }] }),
            MIDDLEWARE_RULE,
        ),
    ] {
        refused(
            api.post(format!("/v1/envs/{env}/deployments"))
                .header("Authorization", &fixture.bearer)
                .body_json(&deploy_body(extra))
                .send()
                .await,
            rule,
        )
        .await;
    }

    refused(
        api.post(format!("/v1/envs/{env}/tools"))
            .header("Authorization", &fixture.bearer)
            .body_json(&json!({
                "release": {
                    "type": "ByCoordinates",
                    "account": fixture.account_email,
                    "name": "Report/v2",
                    "version": "1.0.0"
                },
                "automatic": false
            }))
            .send()
            .await,
        TOOL_RULE,
    )
    .await;

    // None of the refused requests created a deployment.
    let deployments = api
        .get(format!("/v1/envs/{env}/deployments"))
        .header("Authorization", &fixture.bearer)
        .send()
        .await;
    deployments.assert_status_is_ok();
    let deployments: Value = deployments.0.into_body().into_json().await.unwrap();
    assert_eq!(deployments["values"].as_array().unwrap().len(), 1);
}

/// A registry before the name checks accepted any text as a middleware name inside a component's
/// tool binding and stored it. These tests rewrite stored bytes to that shape; the registry must
/// still read the rows, so that the user can remove the binding.
mod stored_invalid_binding_name {
    use crate::api::make_open_api_service;
    use crate::bootstrap::Services;
    use crate::config::{ComponentCompilationConfig, LoginConfig, RegistryServiceConfig};
    use golem_common::model::application::{ApplicationCreation, ApplicationName};
    use golem_common::model::component::{
        ComponentCreation, ComponentName, ComponentUpdate, ToolDeploymentConfigUpdate,
    };
    use golem_common::model::component_metadata::{ComponentMetadata, KnownExports};
    use golem_common::model::environment::{EnvironmentCreation, EnvironmentName};
    use golem_common::model::json::NormalizedJsonValue;
    use golem_common::model::tool::{
        ToolBindingInput, ToolDeclarationConfig, ToolDeploymentMetadata, ToolName,
        ToolProvisionConfig,
    };
    use golem_common::model::tool_middleware::{ToolMiddlewareInstallation, ToolMiddlewareName};
    use golem_common::schema::SchemaGraph;
    use golem_common::schema::tool::{
        CommandBody, CommandIndex, CommandNode, CommandTree, Doc, Globals, Positionals, Tool,
    };
    use golem_schema::Empty;
    use golem_service_base::config::{BlobStorageConfig, LocalFileSystemBlobStorageConfig};
    use golem_service_base::model::auth::AuthCtx;
    use golem_service_base::repo::Blob;
    use golem_service_support::config::{DbConfig, DbSqliteConfig};
    use poem::http::StatusCode;
    use poem::test::TestClient;
    use serde_json::json;
    use std::collections::BTreeMap;
    use test_r::{test, timeout};
    use tokio::task::JoinSet;

    fn config(directory: &std::path::Path) -> RegistryServiceConfig {
        RegistryServiceConfig {
            db: DbConfig::Sqlite(DbSqliteConfig {
                database: directory.join("registry.db").to_string_lossy().into(),
                max_connections: 4,
                foreign_keys: true,
            }),
            login: LoginConfig::Disabled(Empty {}),
            blob_storage: BlobStorageConfig::LocalFileSystem(LocalFileSystemBlobStorageConfig {
                root: directory.join("blobs"),
            }),
            component_compilation: ComponentCompilationConfig::Disabled(Empty {}),
            ..Default::default()
        }
    }

    fn probe_tool() -> Tool {
        let node = |name: &str, subcommands, body| CommandNode {
            name: name.to_string(),
            aliases: Vec::new(),
            doc: Doc::default(),
            http: None,
            globals: Globals::default(),
            subcommands,
            body,
        };
        let body = CommandBody {
            prompt_hint: None,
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
        };
        Tool {
            version: "1.0.0".to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree {
                nodes: vec![
                    node("probe", vec![CommandIndex(1)], None),
                    node("run", Vec::new(), Some(body)),
                ],
            },
            schema: SchemaGraph::empty(),
        }
    }

    /// A component without tools. The committed test wasms do not export the tool guest, so the
    /// tool and its binding are written into the stored metadata afterwards.
    fn creation() -> ComponentCreation {
        ComponentCreation {
            package_metadata: None,
            component_name: ComponentName("probe-tools".into()),
            component_provision_config: Default::default(),
            agent_types: Vec::new(),
            oplog_processor_config: None,
            agent_type_provision_configs: BTreeMap::new(),
            tools: Vec::new(),
            tool_deployment_configs: BTreeMap::new(),
            tool_middlewares: Vec::new(),
            tool_middleware_provision_configs: BTreeMap::new(),
        }
    }

    /// The metadata of a component whose tool `probe` binds the middleware `audit-log` for a
    /// component that the environment does not hold.
    fn metadata_with_binding() -> ComponentMetadata {
        let binding = ToolBindingInput {
            middleware: Some(vec![ToolMiddlewareInstallation {
                name: ToolMiddlewareName::try_from("audit-log").unwrap(),
                version: None,
                parameters: NormalizedJsonValue::new(json!({})),
                account: None,
                secret_keys_readable: None,
                secret_keys_revealable: None,
                filesystem_access: Default::default(),
            }]),
            ..Default::default()
        };
        ComponentMetadata::from_parts_with_tools(
            KnownExports {
                tool_guest_interface: Some("golem:tool/guest@0.1.0".to_string()),
                ..KnownExports::default()
            },
            Vec::new(),
            Vec::new(),
            BTreeMap::new(),
            BTreeMap::from([(
                ToolName::try_from("probe").unwrap(),
                ToolDeploymentMetadata {
                    definition: probe_tool(),
                    configuration: ToolDeclarationConfig {
                        tools: Default::default(),
                        provision: ToolProvisionConfig::default(),
                        binding,
                        initial_permissions: Default::default(),
                    },
                    components: [ComponentName("absent-component".into())].into(),
                    agents: Default::default(),
                },
            )]),
        )
    }

    /// Test only: rewrites every `audit-log` in a stored blob column to `Audit_Log`, which are
    /// the bytes a registry without the name checks writes for that REST request.
    async fn store_invalid_name(pool: &sqlx::SqlitePool, table: &str, column: &str) -> usize {
        const GOOD: &[u8] = b"audit-log";
        const BAD: &[u8] = b"Audit_Log";
        let rows: Vec<(i64, Vec<u8>)> =
            sqlx::query_as(&format!("SELECT rowid, {column} FROM {table}"))
                .fetch_all(pool)
                .await
                .unwrap();
        let mut rewritten = 0;
        for (rowid, mut bytes) in rows {
            let mut hits = 0;
            let mut i = 0;
            while i + GOOD.len() <= bytes.len() {
                if &bytes[i..i + GOOD.len()] == GOOD {
                    bytes[i..i + GOOD.len()].copy_from_slice(BAD);
                    hits += 1;
                    i += GOOD.len();
                } else {
                    i += 1;
                }
            }
            if hits > 0 {
                sqlx::query(&format!("UPDATE {table} SET {column} = ? WHERE rowid = ?"))
                    .bind(bytes)
                    .bind(rowid)
                    .execute(pool)
                    .await
                    .unwrap();
                rewritten += hits;
            }
        }
        rewritten
    }

    #[test]
    #[timeout("300s")]
    async fn a_stored_invalid_binding_name_still_reads_and_can_be_removed() {
        let directory = tempfile::tempdir().unwrap();
        let config = config(directory.path());
        let root = config.initial_accounts["root"].clone();
        let bearer = format!("Bearer {}", root.token.as_ref().unwrap().secret());
        let auth = AuthCtx::system();
        let wasm = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../golem-common/wasm/shopping-cart-resource-versioned.wasm"
        ))
        .unwrap();

        // The registry creates the component.
        let mut tasks = JoinSet::new();
        let services = Services::new_without_component_builtins(&config, &mut tasks)
            .await
            .unwrap();
        let app = services
            .application_service
            .create(
                root.id,
                ApplicationCreation {
                    name: ApplicationName("stored-binding".into()),
                },
                &auth,
            )
            .await
            .unwrap();
        let env = services
            .environment_service
            .create(
                app.id,
                EnvironmentCreation {
                    name: EnvironmentName("test".into()),
                    compatibility_check: false,
                    tool_compatibility_mode: Default::default(),
                    version_check: false,
                    security_overrides: false,
                },
                &auth,
            )
            .await
            .unwrap();
        let user_auth = services
            .auth_service
            .authenticate_token(root.token.clone().unwrap())
            .await
            .unwrap();
        let component = services
            .component_write_service
            .create(env.id, creation(), wasm, None, &user_auth)
            .await
            .unwrap();
        drop(services);
        tasks.shutdown().await;

        // The same rows as an older registry writes them for the name `Audit_Log`.
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!(
                "sqlite://{}",
                directory.path().join("registry.db").display()
            ))
            .await
            .unwrap();
        sqlx::query("UPDATE component_revisions SET metadata = ?")
            .bind(Blob::new(metadata_with_binding()))
            .execute(&pool)
            .await
            .unwrap();
        assert!(store_invalid_name(&pool, "component_revisions", "metadata").await > 0);
        pool.close().await;

        // After a restart, the rows still read and the binding can be removed.
        let mut tasks = JoinSet::new();
        let services = Services::new_without_component_builtins(&config, &mut tasks)
            .await
            .unwrap();
        let api = TestClient::new(make_open_api_service(&services));
        let user_auth = services
            .auth_service
            .authenticate_token(root.token.clone().unwrap())
            .await
            .unwrap();
        for path in [
            format!("/v1/components/{}", component.id),
            format!("/v1/envs/{}/components", env.id),
        ] {
            let response = api.get(&path).header("Authorization", &bearer).send().await;
            response.assert_status(StatusCode::OK);
        }
        let stored = services
            .component_service
            .get_staged_component(component.id, &user_auth)
            .await
            .unwrap();
        assert_eq!(
            stored.metadata.tools()[&ToolName::try_from("probe").unwrap()]
                .configuration
                .binding
                .middleware
                .as_ref()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            stored.metadata.tools()[&ToolName::try_from("probe").unwrap()].components,
            std::collections::BTreeSet::from([ComponentName("absent-component".into())])
        );

        services
            .component_write_service
            .update(
                component.id,
                ComponentUpdate {
                    package_metadata: None,
                    current_revision: component.revision,
                    component_provision_config: None,
                    agent_types: None,
                    oplog_processor_config: None,
                    agent_type_provision_config_updates: None,
                    tools: None,
                    tool_deployment_config_updates: Some(BTreeMap::from([(
                        ToolName::try_from("probe").unwrap(),
                        ToolDeploymentConfigUpdate {
                            tool: None,
                            provision: None,
                            binding: Some(ToolBindingInput::default()),
                            initial_permissions: None,
                            components: Some(Default::default()),
                            agents: None,
                        },
                    )])),
                    tool_middlewares: None,
                    tool_middleware_provision_config_updates: None,
                    allow_incompatible_config: false,
                },
                None,
                None,
                &user_auth,
            )
            .await
            .unwrap();
        let updated = services
            .component_service
            .get_staged_component(component.id, &user_auth)
            .await
            .unwrap();
        assert!(
            updated.metadata.tools()[&ToolName::try_from("probe").unwrap()]
                .configuration
                .binding
                .middleware
                .is_none()
        );
        assert!(
            updated.metadata.tools()[&ToolName::try_from("probe").unwrap()]
                .components
                .is_empty()
        );
        api.get(format!("/v1/components/{}", component.id))
            .header("Authorization", &bearer)
            .send()
            .await
            .assert_status(StatusCode::OK);

        tasks.shutdown().await;
    }
}
