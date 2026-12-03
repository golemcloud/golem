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

use super::assert_json_content_type;
use crate::custom_api::http_test_context::{HttpTestContext, per_database_test_context};
use golem_client::api::{RegistryServiceClient, WorkerClient, WorkerClientLive, WorkerError};
use golem_client::model::GetOplogResponse;
use golem_common::agent_key;
use golem_common::base_model::http_api_deployment::HttpApiDeploymentAgentOptions;
use golem_common::model::OwnedAgentId;
use golem_common::model::caller::{Pair, PublicCaller, PublicPrincipal};
use golem_common::model::http_api_deployment::{
    HttpApiDeploymentAgentSecurity, TestSessionHeaderAgentSecurity,
};
use golem_common::model::oplog::public_oplog_entry::AgentInvocationStartedParams;
use golem_common::model::oplog::{
    OplogInclude, OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
    PublicOplogPageEntry,
};
use golem_common::model::permission_share::{
    PermissionShareCreation, PermissionShareData, PermissionShareName,
};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::oplog::OplogView;
use integration_tests::agents::lookup_keyed_agent;
use pretty_assertions::assert_eq;
use reqwest::StatusCode;
use serde_json::{Value, json};
use test_r::define_matrix_dimension;
use test_r::{inherit_test_dep, test};

inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(
    #[tagged_as("postgres")]
    EnvBasedTestDependencies
);
inherit_test_dep!(
    #[tagged_as("sqlite")]
    EnvBasedTestDependencies
);

const TEST_SESSION_HEADER: &str = "x-golem-test-session";
const BOB_SESSION: &str = "{ \"subject\": \"bob\", \"email\": \"bob@golem.cloud\"}";

async fn build_test_context(deps: &EnvBasedTestDependencies) -> HttpTestContext {
    HttpTestContext::builder("golem_it_agent_sdk_ts", "golem-it:agent-sdk-ts")
        .agent_with(
            "PrincipalAgent",
            HttpApiDeploymentAgentOptions {
                security: Some(HttpApiDeploymentAgentSecurity::TestSessionHeader(
                    TestSessionHeaderAgentSecurity {
                        header_name: TEST_SESSION_HEADER.to_string(),
                    },
                )),
            },
        )
        .build(deps)
        .await
        .unwrap()
}

per_database_test_context!(HttpTestContext, build_test_context);

/// An anonymous caller has no reference.
fn assert_anonymous(value: &Value) {
    assert_eq!(value["kind"], "anonymous");
    assert!(value.get("ref").is_none_or(Value::is_null), "{value}");
}

/// The JSON body of a GET of `path` with the test session `session`, if any. Checks the JSON
/// content type, not the status.
async fn principal(
    agent: &HttpTestContext,
    path: &str,
    session: Option<&str>,
) -> anyhow::Result<Value> {
    let mut request = agent.get(path);
    if let Some(session) = session {
        request = request.header(TEST_SESSION_HEADER, session);
    }
    let response = request.send().await?;
    assert_json_content_type(&response);
    Ok(response.json().await?)
}

define_matrix_dimension!(db: HttpTestContext -> "postgres", "sqlite");

#[test]
#[tracing::instrument]
async fn principal_auto_injection(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/principal-agent/test-agent/echo-principal")
        .send()
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    assert_json_content_type(&response);

    let body: Value = response.json().await?;
    assert_anonymous(&body["value"]);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn principal_auto_injection_middle_segment(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let body = principal(
        agent,
        "/principal-agent/test-agent/echo-principal-mid/foo-value/1",
        None,
    )
    .await?;

    assert_anonymous(&body["value"]);
    assert_eq!(body["foo"], "foo-value");
    assert_eq!(body["bar"], 1.0);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn principal_auto_injection_last_segment(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let body = principal(
        agent,
        "/principal-agent/test-agent/echo-principal-last/foo-value/2",
        None,
    )
    .await?;

    assert_anonymous(&body["value"]);
    assert_eq!(body["foo"], "foo-value");
    assert_eq!(body["bar"], 2.0);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn default_test_header_oidc_principal(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let body = principal(
        agent,
        "/principal-agent/test-agent/authed-principal",
        Some("{}"),
    )
    .await?;
    // The pair is the session's issuer and subject, never the email or the name.
    assert_eq!(
        body,
        json!({
            "value": {
                "kind": "user",
                "ref": { "issuer": "http://test-idp.com", "subject": "test-user" }
            }
        })
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn test_header_oidc_principal_with_overrides(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let body = principal(
        agent,
        "/principal-agent/test-agent/authed-principal",
        Some(BOB_SESSION),
    )
    .await?;
    // The email of the session never takes part in the pair.
    assert_eq!(
        body,
        json!({
            "value": {
                "kind": "user",
                "ref": { "issuer": "http://test-idp.com", "subject": "bob" }
            }
        })
    );

    Ok(())
}

/// The callers of the `authedPrincipal` starts in an oplog.
fn authed_principal_callers(oplog: &[PublicOplogEntryWithIndex]) -> Vec<PublicCaller> {
    oplog
        .method_starts("authedPrincipal")
        .into_iter()
        .map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
                invocation: PublicAgentInvocation::AgentMethodInvocation(params),
                ..
            }) => params.caller.clone(),
            other => unreachable!("method_starts returned {other:?}"),
        })
        .collect()
}

/// Shares a permission of the owner of `agent` with `target`.
async fn share_with(
    agent: &HttpTestContext,
    target: &TestUserContext<EnvBasedTestDependencies>,
    name: &str,
    permission: String,
) -> anyhow::Result<()> {
    let client = agent
        .user
        .deps
        .registry_service()
        .client(&agent.user.token)
        .await;
    client
        .create_permission_share(
            &agent.user.account_id.0,
            &PermissionShareCreation {
                target_account_email: target.account_email.clone(),
                name: PermissionShareName(name.to_string()),
                data: PermissionShareData {
                    lower_positive: vec![permission],
                    lower_negative: Vec::new(),
                    upper_positive: Vec::new(),
                    upper_negative: Vec::new(),
                },
            },
        )
        .await?;
    Ok(())
}

/// Calls `authedPrincipal` as bob on an agent of its own, and returns the ID of that agent.
async fn bob_called_agent(agent: &HttpTestContext) -> anyhow::Result<OwnedAgentId> {
    // A key of its own: the other tests of this context call the same method on `test-agent`
    // with other callers.
    let agent_name = format!("oplog-claims-{}", uuid::Uuid::new_v4());
    let response = agent
        .get(&format!("/principal-agent/{agent_name}/authed-principal"))
        .header(TEST_SESSION_HEADER, BOB_SESSION)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);

    // The agent that the route created, found by its key.
    let component = agent
        .user
        .get_latest_component_revision(&agent.component_id)
        .await?;
    lookup_keyed_agent(
        &agent.user,
        &component,
        &agent_key!("PrincipalAgent", agent_name),
    )
    .await
}

/// The first page of the oplog of `agent_id` that `client` reads with the claims.
async fn claims_oplog(
    client: &WorkerClientLive,
    agent: &HttpTestContext,
    agent_id: &OwnedAgentId,
) -> Result<GetOplogResponse, golem_client::Error<WorkerError>> {
    client
        .get_oplog(
            &agent.env_id.0,
            &agent_id.agent_id.0,
            Some(1),
            100,
            None,
            None,
            Some(&OplogInclude::Claims),
            None,
            None,
            None,
            None,
        )
        .await
}

#[test]
#[tracing::instrument]
async fn owner_reads_claims_only_on_request(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let agent_id = bob_called_agent(agent).await?;
    let bob = Pair::new("http://test-idp.com", "bob");

    // The owner reads the oplog: bob in both roles, without claims.
    let callers =
        authed_principal_callers(&agent.user.get_oplog(&agent_id, OplogIndex::INITIAL).await?);
    assert!(!callers.is_empty());
    for caller in &callers {
        assert!(matches!(&caller.original, PublicPrincipal::User(user) if user.pair == bob));
        assert_eq!(caller.immediate, caller.original);
        assert!(caller.original.claims().is_none(), "{caller:?}");
    }

    // The owner asks for the claims: both roles show them.
    let callers = authed_principal_callers(
        &agent
            .user
            .get_oplog_with_claims(&agent_id, OplogIndex::INITIAL)
            .await?,
    );
    assert!(!callers.is_empty());
    for caller in &callers {
        for role in [&caller.original, &caller.immediate] {
            assert_eq!(
                role.claims().unwrap().to_value().unwrap()["sub"],
                "bob",
                "{caller:?}"
            );
        }
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn oplog_rejects_an_unknown_include(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let agent_id = bob_called_agent(agent).await?;

    // Another value of `include` is refused.
    let owner_client = agent
        .user
        .deps
        .worker_service()
        .worker_http_client(&agent.user.token)
        .await;
    let mut url = owner_client.context.base_url.clone();
    url.path_segments_mut().unwrap().extend([
        "v1",
        "runtime",
        "envs",
        &agent.env_id.0.to_string(),
        "agents",
        &agent_id.agent_id.to_string(),
        "oplog",
    ]);
    url.query_pairs_mut()
        .append_pair("count", "10")
        .append_pair("include", "other");
    let response = reqwest::Client::new()
        .get(url)
        .bearer_auth(agent.user.token.secret())
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn claims_need_the_oplog_read_permission(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let agent_id = bob_called_agent(agent).await?;
    let deps = &agent.user.deps;

    // An account that may see the application but not the oplog gets no claims.
    let viewer = deps.user().await?;
    share_with(
        agent,
        &viewer,
        "app-view",
        format!(
            "application({}/{}) @ {} : view :",
            agent.user.account_email.as_str(),
            agent.application_name,
            viewer.account_email.as_str()
        ),
    )
    .await?;
    let viewer_client = deps
        .worker_service()
        .worker_http_client(&viewer.token)
        .await;
    let result = claims_oplog(&viewer_client, agent, &agent_id).await;
    // A denial on an agent named by its ID is the answer of an unknown ID, whatever the verb
    // (5.3 Rule 21).
    assert!(
        matches!(
            result,
            Err(golem_client::Error::Item(WorkerError::Error404(_)))
        ),
        "{result:?}"
    );

    // An account with the oplog read permission gets the claims.
    let reader = deps.user().await?;
    share_with(
        agent,
        &reader,
        "oplog-read",
        format!(
            "oplog({}/{}/{}/{}/{}) @ {} : read : *",
            agent.user.account_email.as_str(),
            agent.application_name,
            agent.environment_name,
            "golem-it:agent-sdk-ts",
            agent_id.agent_id,
            reader.account_email.as_str()
        ),
    )
    .await?;
    let reader_client = deps
        .worker_service()
        .worker_http_client(&reader.token)
        .await;
    let page = claims_oplog(&reader_client, agent, &agent_id).await?;
    let entries = page
        .entries
        .into_iter()
        .filter_map(|entry| match entry {
            PublicOplogPageEntry::Included(entry) => Some(entry),
            PublicOplogPageEntry::Omitted(_) => None,
        })
        .collect::<Vec<_>>();
    let callers = authed_principal_callers(&entries);
    assert!(!callers.is_empty());
    for caller in &callers {
        assert_eq!(
            caller.original.claims().unwrap().to_value().unwrap()["sub"],
            "bob",
            "{caller:?}"
        );
    }

    Ok(())
}
