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
use anyhow::anyhow;
use golem_api_grpc::proto::golem::worker::InvocationRejectionReason;
use golem_api_grpc::proto::golem::worker::v1::worker_service_client::WorkerServiceClient;
use golem_api_grpc::proto::golem::worker::v1::{InvokeAgentRequest, invoke_agent_response};
use golem_client::api::{
    AgentClient, AgentError, InvocationClient, InvocationClientLive,
    InvocationError as InvocationApiError, RegistryServiceClient,
};
use golem_client::model::{
    AgentInvocationMode, AgentInvocationRequest, InvocationKind, InvocationOutcome, InvocationPage,
    InvocationState, InvocationSummary,
};
use golem_common::base_model::api::error_code;
use golem_common::model::agent::{OwnedAgentId, ParsedAgentKey};
use golem_common::model::auth::TokenSecret;
use golem_common::model::caller::{
    Caller, ClaimVisibility, Claims, Pair, Principal, PrincipalRef, PublicCaller, TokenProvenance,
    ToolPrincipal, UserPrincipal,
};
use golem_common::model::card::EffectiveSurface;
use golem_common::model::component::{
    ComponentUpdate, ToolDeploymentConfigUpdate, ToolProvisionConfigUpdate,
};
use golem_common::model::environment::Environment;
use golem_common::model::invocation_session_public::{
    INVOCATION_SESSION_VERSION, PublicClientMessage, PublicErrorCode, PublicNativeToolTarget,
    PublicServerMessage, PublicTypedValue,
};
use golem_common::model::oplog::OplogInclude;
use golem_common::model::plan::PlanId;
use golem_common::model::tool::{ToolBindingInput, ToolFilesystemAccess};
use golem_common::model::{AgentStatus, IdempotencyKey, PromiseId, Timestamp};
use golem_common::schema::public_json::{PublicSchemaValueError, encode_public_schema_value};
use golem_common::schema::{
    ExternalSchemaValue, ExternalTypedSchemaValue, FromSchema, IntoSchema, IntoTypedSchemaValue,
    TypedSchemaValue,
};
use golem_common::{agent_key, data_value};
use golem_service_base::model::auth::{AuthCtx, UserAuthCtx};
use golem_test_framework::components::worker_service::{
    WorkerService, restartable::RestartableWorkerService,
};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::invocation_error::InvocationError;
use golem_test_framework::dsl::invocation_session::{
    InvocationStartBuilder, SessionTerminal, id_target,
};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, component_update, poll_until, within};
use golem_test_framework::local_http::LocalHttpServer;
use integration_tests::api_error::assert_api_error;
use integration_tests::public_session::PublicInvocationSocket;
use integration_tests::registry::{env_path, share_permissions};
use integration_tests::standalone_tool::{
    IDEMPOTENCY_KEY, StandaloneToolCall, TOOL_NAME, no_stream_input,
};
use pretty_assertions::assert_eq;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use uuid::Uuid;

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

#[test]
#[timeout("3 minutes")]
async fn standalone_tool_await_returns_202_and_continues_once(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let effects = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let server = LocalHttpServer::serve(axum::Router::new().route(
        "/",
        axum::routing::post({
            let effects = effects.clone();
            let release = release.clone();
            move || {
                let effects = effects.clone();
                let release = release.clone();
                async move {
                    effects.fetch_add(1, Ordering::SeqCst);
                    release.acquire().await.unwrap().forget();
                    axum::http::StatusCode::NO_CONTENT
                }
            }
        }),
    ))
    .await?;
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let provider = user
        .component(&env.id, "golem_it_tool_streaming_rust_provider_release")
        .store()
        .await?;
    user.registry_service_client()
        .await
        .update_component(
            &provider.id.0,
            &ComponentUpdate {
                tool_deployment_config_updates: Some(BTreeMap::from([(
                    "streaming".try_into().unwrap(),
                    ToolDeploymentConfigUpdate {
                        tool: None,
                        provision: Some(ToolProvisionConfigUpdate {
                            config: None,
                            env: Some(BTreeMap::from([(
                                "NATIVE_ORDER_HTTP_PORT".into(),
                                server.port().to_string(),
                            )])),
                            plugin_updates: Vec::new(),
                            files_to_add_or_update: BTreeMap::new(),
                            files_to_remove: Vec::new(),
                            file_permission_updates: BTreeMap::new(),
                        }),
                        binding: Some(ToolBindingInput {
                            filesystem_access: ToolFilesystemAccess::Allowed,
                            ..Default::default()
                        }),
                        initial_permissions: None,
                        components: None,
                        agents: None,
                    },
                )])),
                ..component_update(provider.revision)
            },
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await?;
    user.deploy_environment(env.id).await?;
    let service = deps.worker_service();
    let http = service.base_http_client().await;
    let input: ExternalTypedSchemaValue = StandaloneToolInput {
        value: "standalone-held-effect".into(),
    }
    .into_typed_schema_value()?
    .try_into()
    .map_err(anyhow::Error::msg)?;
    let url = format!(
        "http://{}:{}/v1/runtime/envs/{}/tools/streaming/invocations",
        service.http_host(),
        service.http_port(),
        env.id
    );
    let submit = || {
        http.post(&url)
            .bearer_auth(user.token.secret())
            .header("Idempotency-Key", "bounded-await")
            .json(&json!({"commandPath": ["no-stream"], "input": input, "mode": "await"}))
            .send()
    };
    let response = tokio::time::timeout(ACCEPT_TIMEOUT, submit()).await??;
    assert_eq!(response.status().as_u16(), 202);
    let id = response.headers()["Golem-Invocation-Id"]
        .to_str()?
        .to_string();
    assert_eq!(
        response.headers()["Golem-Environment-Id"].to_str()?,
        env.id.to_string()
    );
    let receipt: Value = response.json().await?;
    assert_eq!(receipt["invocationId"], id);
    assert!(receipt["result"].is_null(), "{receipt}");
    poll_until(
        ACCEPT_TIMEOUT,
        LOOKUP_POLL,
        "the held external effect",
        || async {
            Ok(if effects.load(Ordering::SeqCst) == 1 {
                Ok(())
            } else {
                Err("effect not reached".into())
            })
        },
    )
    .await?;
    let client = service.invocation_http_client(&user.token).await;
    let pending = client.get_invocation(&env.id.0, &id, None).await?;
    assert_eq!(pending.summary.invocation_id, id);
    assert_ne!(pending.summary.state, InvocationState::Completed);
    release.add_permits(1);
    let completed = poll_until(
        ACCEPT_TIMEOUT,
        LOOKUP_POLL,
        "completion after HTTP 202",
        || async {
            let found = client.get_invocation(&env.id.0, &id, None).await?;
            Ok(if found.summary.state == InvocationState::Completed {
                Ok(found)
            } else {
                Err(format!("{:?}", found.summary.state))
            })
        },
    )
    .await?;
    assert!(serde_json::to_string(&completed.result)?.contains("no-stream:standalone-held-effect"));
    let repeated = submit().await?;
    assert_eq!(repeated.status().as_u16(), 200);
    assert_eq!(repeated.headers()["Golem-Invocation-Id"].to_str()?, id);
    let repeated: Value = repeated.json().await?;
    assert_eq!(repeated["invocationId"], id);
    assert_eq!(
        repeated["result"],
        serde_json::to_value(&completed.result)?["result"]
    );
    for _ in 0..2 {
        let found = client.get_invocation(&env.id.0, &id, None).await?;
        assert_eq!(
            serde_json::to_value(found)?,
            serde_json::to_value(&completed)?
        );
        assert_eq!(effects.load(Ordering::SeqCst), 1);
    }
    Ok(())
}

/// How long a test waits for an agent to suspend at its promise, or for the awaited call to be
/// accepted.
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);
/// How often a test looks the awaited call up until it is accepted.
const LOOKUP_POLL: Duration = Duration::from_millis(100);
/// How long a test waits for the agent to fail after its background work traps.
const FAIL_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(IntoSchema)]
struct StandaloneToolInput {
    value: String,
}

struct ToolInvocationReceipt {
    invocation_id: String,
    body: Value,
}

/// The one invocation of `agent` that has the idempotency key `key`.
async fn lookup_one(
    client: &InvocationClientLive,
    environment_id: &Uuid,
    agent: &Uuid,
    key: &IdempotencyKey,
) -> anyhow::Result<InvocationSummary> {
    let mut found = client
        .lookup_invocations(environment_id, Some(agent), None, None, None, &key.value)
        .await?
        .invocations;
    assert_eq!(found.len(), 1, "one invocation per key and agent");
    Ok(found.remove(0))
}

/// The optional parameters of a `list_invocations` request.
#[derive(Default)]
struct ListQuery<'a> {
    operation: Option<&'a str>,
    states: Option<&'a [InvocationState]>,
    kind: Option<InvocationKind>,
    since: Option<jiff::Timestamp>,
    until: Option<jiff::Timestamp>,
    page_size: Option<u32>,
    cursor: Option<&'a str>,
}

async fn list_invocations(
    client: &InvocationClientLive,
    environment_id: &Uuid,
    agent: &Uuid,
    query: ListQuery<'_>,
) -> Result<InvocationPage, golem_client::Error<InvocationApiError>> {
    client
        .list_invocations(
            environment_id,
            agent,
            query.operation,
            query.states,
            query.kind.as_ref(),
            query.since.as_ref(),
            query.until.as_ref(),
            query.page_size,
            query.cursor,
        )
        .await
}

#[test]
#[timeout("6m")]
async fn standalone_tool_invocations_survive_service_restart_and_keep_caller_scope(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let other = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let caller = user
        .component(&env.id, "golem_it_tool_streaming_rust_caller_release")
        .name("standalone-tool:caller")
        .store()
        .await?;
    let component = user
        .component(&env.id, "golem_it_tool_streaming_rust_provider_release")
        .name("standalone-tool:provider")
        .with_tool_agent_binding("streaming", "ToolStreamingCaller")?
        .store()
        .await?;
    let registry = user.registry_service_client().await;
    let binding_update = ComponentUpdate {
        tool_deployment_config_updates: Some(BTreeMap::from([(
            "streaming".try_into().unwrap(),
            ToolDeploymentConfigUpdate {
                tool: None,
                provision: None,
                binding: Some(Default::default()),
                initial_permissions: Some(Default::default()),
                components: Some([caller.component_name.clone()].into()),
                agents: None,
            },
        )])),
        ..component_update(component.revision)
    };
    let updated = registry
        .update_component(
            &component.id.0,
            &binding_update,
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await?;
    user.deploy_environment(env.id).await?;
    let agent = user
        .start_agent(
            &caller.id,
            agent_key!("ToolStreamingCaller", "hosted-invocation-list"),
        )
        .await?;
    let prefix = env_path(&user, &env);
    let grantee = other.account_email.as_str();
    share_permissions(
        &user,
        &other,
        "standalone-tool-invocation-access",
        vec![
            format!("environment({prefix}) @ {grantee} : view :"),
            format!("component({prefix}/*) @ {grantee} : view : *"),
            format!("agent({prefix}/*/*) @ {grantee} : view : *"),
            format!("agent({prefix}/*/*) @ {grantee} : invoke : *"),
            format!("tool({prefix}/streaming) @ {grantee} : invoke : *"),
        ],
    )
    .await?;
    let service = RestartableWorkerService::start(deps).await?;
    let http = service.base_http_client().await;
    let base = format!(
        "http://{}:{}/v1/runtime/envs/{}",
        service.http_host(),
        service.http_port(),
        env.id
    );
    let input: ExternalTypedSchemaValue = StandaloneToolInput {
        value: "scope-and-restart".into(),
    }
    .into_typed_schema_value()?
    .try_into()
    .map_err(anyhow::Error::msg)?;
    for forbidden in ["toolName", "idempotencyKey"] {
        let mut request = json!({"commandPath": ["no-stream"], "input": input, "mode": "await"});
        request[forbidden] = json!("body-must-not-override-identity");
        let rejected = http
            .post(format!("{base}/tools/streaming/invocations"))
            .bearer_auth(user.token.secret())
            .json(&request)
            .send()
            .await?;
        assert_eq!(rejected.status().as_u16(), 400, "body field {forbidden}");
    }
    let removed = http
        .post(format!("{base}/invoke-tool"))
        .bearer_auth(user.token.secret())
        .json(&json!({"toolName": "streaming", "commandPath": ["no-stream"], "input": input}))
        .send()
        .await?;
    assert_eq!(removed.status().as_u16(), 404);
    let invoke =
        async |token: &TokenSecret, hosted: bool| -> anyhow::Result<ToolInvocationReceipt> {
            let response = http
                .post(format!("{base}/tools/streaming/invocations"))
                .bearer_auth(token.secret())
                .header("Idempotency-Key", "shared-key")
                .json(&json!({
                    "agentId": hosted.then_some(agent.agent_id),
                    "commandPath": ["no-stream"],
                    "input": input, "mode": "await",
                }))
                .send()
                .await?;
            let status = response.status();
            if !status.is_success() {
                anyhow::bail!(
                    "tool invocation returned {status}: {}",
                    response.text().await?
                );
            }
            let id = response
                .headers()
                .get("Golem-Invocation-Id")
                .expect("acceptance header")
                .to_str()?
                .to_string();
            assert_eq!(
                response
                    .headers()
                    .get("Golem-Environment-Id")
                    .unwrap()
                    .to_str()?,
                env.id.to_string()
            );
            let body: Value = response.json().await?;
            assert_eq!(
                status.as_u16(),
                if body["result"].is_null() { 202 } else { 200 }
            );
            let invocations = service.invocation_http_client(token).await;
            poll_until(
                ACCEPT_TIMEOUT,
                LOOKUP_POLL,
                "the accepted tool result",
                || async {
                    let invocation = invocations.get_invocation(&env.id.0, &id, None).await?;
                    Ok(if invocation.summary.state == InvocationState::Completed {
                        Ok(())
                    } else {
                        Err(format!("{:?}", invocation.summary.state))
                    })
                },
            )
            .await?;
            Ok(ToolInvocationReceipt {
                invocation_id: id,
                body,
            })
        };
    let ToolInvocationReceipt {
        invocation_id: id,
        body: receipt,
    } = invoke(&user.token, false)
        .await
        .map_err(|err| anyhow!("owner standalone invocation: {err}"))?;
    // Completed standalone invocation → public tool owner and identical result after restart.
    assert_eq!(
        id,
        format!(
            "tool:streaming.{}",
            receipt["idempotencyKey"].as_str().unwrap()
        )
    );
    let client = service.invocation_http_client(&user.token).await;
    verify_standalone_result_after_service_restart(&service, &client, env.id.0, &id).await?;
    let repeated = invoke(&user.token, false).await?;
    assert_eq!(repeated.invocation_id, id);
    assert!(
        !repeated.body["result"].is_null(),
        "the recorded result is returned inline"
    );
    let other_client = service.invocation_http_client(&other.token).await;
    // Same external key, other caller scope → not found, then a distinct invocation.
    assert_api_error(
        &other_client
            .lookup_invocations(
                &env.id.0,
                None,
                Some("streaming"),
                Some("no-stream"),
                None,
                "shared-key",
            )
            .await,
        404,
        error_code::INVOCATION_NOT_FOUND,
    );
    let ToolInvocationReceipt {
        invocation_id: other_id,
        ..
    } = invoke(&other.token, false)
        .await
        .map_err(|err| anyhow!("other-user standalone invocation: {err}"))?;
    assert_ne!(other_id, id);
    assert_eq!(
        other_client
            .lookup_invocations(
                &env.id.0,
                None,
                Some("streaming"),
                Some("no-stream"),
                None,
                "shared-key"
            )
            .await?
            .invocations[0]
            .invocation_id,
        other_id
    );
    // Hosted invocation → agent-owned identity; standalone owners do not enter agent listing.
    let ToolInvocationReceipt {
        invocation_id: hosted_id,
        ..
    } = invoke(&user.token, true)
        .await
        .map_err(|err| anyhow!("owner hosted invocation: {err}"))?;
    assert!(hosted_id.starts_with(&format!("{}.", agent.agent_id)));
    let hosted = list_invocations(
        &client,
        &env.id.0,
        &agent.agent_id.0,
        ListQuery {
            kind: Some(InvocationKind::Tool),
            ..Default::default()
        },
    )
    .await?;
    assert!(
        hosted
            .invocations
            .iter()
            .any(|item| item.invocation_id == hosted_id
                && item.operation.as_deref() == Some("tool:streaming/no-stream")
                && item.state == InvocationState::Completed)
    );
    let agents: Value = http
        .get(format!("{base}/agent-types/ToolStreamingCaller/agents"))
        .bearer_auth(user.token.secret())
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let agents = agents["workers"].as_array().expect("agent listing");
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0]["agentId"], serde_json::to_value(agent.agent_id)?);

    // Tool removed after acceptance → get, cancel and full-key lookup still resolve history.
    registry
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                tools: Some(vec![]),
                ..component_update(updated.revision)
            },
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await?;
    user.deploy_environment(env.id).await?;
    verify_invocation_history_after_tool_removal(
        &service,
        &client,
        env.id.0,
        &id,
        &hosted_id,
        agent.agent_id.0,
    )
    .await
}

async fn verify_standalone_result_after_service_restart(
    service: &RestartableWorkerService,
    client: &InvocationClientLive,
    environment_id: Uuid,
    id: &str,
) -> anyhow::Result<()> {
    let before = client.get_invocation(&environment_id, id, None).await?;
    assert_eq!(before.summary.state, InvocationState::Completed);
    assert!(matches!(before.result, Some(InvocationOutcome::Tool(_))));
    service.restart().await;
    // Completed standalone result → identical public history after service reconstruction.
    let after = client.get_invocation(&environment_id, id, None).await?;
    assert_eq!(after.summary.invocation_id, id);
    assert_eq!(serde_json::to_value(after)?, serde_json::to_value(before)?);
    Ok(())
}

async fn verify_invocation_history_after_tool_removal(
    service: &RestartableWorkerService,
    client: &InvocationClientLive,
    environment_id: Uuid,
    id: &str,
    hosted_id: &str,
    agent_id: Uuid,
) -> anyhow::Result<()> {
    service.restart().await;
    // Full-key history survives removal. Partial standalone lookup hides removed declarations;
    // an authorized agent lookup can explain that the command is required.
    assert_eq!(
        client
            .get_invocation(&environment_id, id, None)
            .await?
            .summary
            .invocation_id,
        id
    );
    assert_eq!(
        client
            .cancel_invocation(&environment_id, id)
            .await?
            .invocation_id,
        id
    );
    for (owner, expected) in [(None, id), (Some(&agent_id), hosted_id)] {
        let found = client
            .lookup_invocations(
                &environment_id,
                owner,
                Some("streaming"),
                Some("no-stream"),
                None,
                "shared-key",
            )
            .await?;
        assert_eq!(found.invocations[0].invocation_id, expected);
        let (status, code) = if owner.is_some() {
            (400, error_code::TYPE_CHECKER_ERROR)
        } else {
            (404, error_code::INVOCATION_NOT_FOUND)
        };
        assert_api_error(
            &client
                .lookup_invocations(
                    &environment_id,
                    owner,
                    Some("streaming"),
                    None,
                    None,
                    "shared-key",
                )
                .await,
            status,
            code,
        );
    }
    Ok(())
}

/// Asserts that `seen`, the answer for `real`, is `unknown`, the answer for `missing`, with
/// `missing` replaced by `real`, so the answer does not tell that `real` exists.
#[track_caller]
fn assert_looks_unknown(
    route: &str,
    seen: &(StatusCode, String),
    unknown: &(StatusCode, String),
    real: &str,
    missing: &str,
) {
    assert_eq!(unknown.0, StatusCode::NOT_FOUND, "{route}: {unknown:?}");
    assert_eq!(
        seen,
        &(unknown.0, unknown.1.replace(missing, real)),
        "{route}"
    );
}

/// Only the starter of a standalone invocation reaches it. Another caller who may view and
/// invoke everything in the environment gets the answer of an invocation or an owner that does
/// not exist. The starter who names the owner by agent ID gets `NOT_AN_AGENT`, and the refusal
/// changes nothing. A session start on the owner is a validation rejection for the starter and
/// the system, on gRPC and on the public WebSocket session.
#[test]
#[timeout("6m")]
async fn standalone_tool_invocations_answer_only_their_starter(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let call = StandaloneToolCall::start(deps).await?;
    let starter = &call.starter.token;
    let other = &call.other.token;
    let id = call.invocation_id().to_string();
    let missing_id = format!("tool:{TOOL_NAME}.{}", Uuid::new_v4());

    // Another caller's get and cancel by invocation ID → the answer of a missing invocation.
    for (route, method, suffix) in [
        ("get", Method::GET, ""),
        ("cancel", Method::POST, "/cancel"),
    ] {
        let seen = call
            .rest(other, method.clone(), &format!("invocations/{id}{suffix}"))
            .await?;
        let unknown = call
            .rest(other, method, &format!("invocations/{missing_id}{suffix}"))
            .await?;
        assert_looks_unknown(route, &seen, &unknown, &id, &missing_id);
    }
    // Another caller's lookup by the starter's key → the answer of a key without an invocation.
    // The key names the caller's own scope, so this checks the key scope only.
    let missing_key = Uuid::new_v4().to_string();
    let seen = call.lookup(other, IDEMPOTENCY_KEY).await?;
    let unknown = call.lookup(other, &missing_key).await?;
    assert_looks_unknown("lookup", &seen, &unknown, IDEMPOTENCY_KEY, &missing_key);

    // Requests that name the owner by agent ID → the answer of a missing owner for another
    // caller, and NOT_AN_AGENT for the starter.
    let owner = call.owner().to_string();
    let missing_owner = call.missing_owner().to_string();
    let promise = json!({ "oplogIdx": 7, "fingerprint": Uuid::new_v4(), "data": [] });
    for (route, method, suffix, request) in [
        ("delete", Method::DELETE, "", None),
        ("oplog", Method::GET, "/oplog?count=10", None),
        ("complete", Method::POST, "/complete", Some(&promise)),
    ] {
        let seen = call
            .rest_with_body(
                other,
                method.clone(),
                &format!("agents/{owner}{suffix}"),
                request,
            )
            .await?;
        let unknown = call
            .rest_with_body(
                other,
                method.clone(),
                &format!("agents/{missing_owner}{suffix}"),
                request,
            )
            .await?;
        assert_looks_unknown(route, &seen, &unknown, &owner, &missing_owner);
        let (status, body) = call
            .rest_with_body(starter, method, &format!("agents/{owner}{suffix}"), request)
            .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "starter, {route}: {body}");
        assert_eq!(
            serde_json::from_str::<Value>(&body)?["code"],
            error_code::NOT_AN_AGENT,
            "starter, {route}: {body}"
        );
    }

    // A session start that names the owner by agent ID → a validation rejection for the
    // starter and the system, so that an RPC caller does not retry it. The starter check
    // compares only the account, so the starter's plan and grants stay empty.
    let starter_auth = AuthCtx::User(UserAuthCtx {
        account_id: call.starter.account_id,
        account_email: call.starter.account_email.clone(),
        account_plan_id: PlanId(Uuid::nil()),
        account_roles: BTreeSet::new(),
        effective_surface: EffectiveSurface::default(),
        delegation_surface: None,
        authenticated_by: None,
    });
    let owner_target = OwnedAgentId::new(call.env().id, &call.owner());
    for (who, auth) in [("starter", starter_auth), ("system", AuthCtx::System)] {
        let start = InvocationStartBuilder::new(call.caller_component(), "no-stream", auth)
            .on_agent(&owner_target)
            .build()?;
        let outcome = call.starter.open_session(start).await?.collect().await?;
        match outcome.terminal {
            SessionTerminal::Rejected(InvocationError::Rejected { rejected, .. }) => assert_eq!(
                rejected.reason,
                InvocationRejectionReason::Validation as i32,
                "{who}, session start: {rejected:?}"
            ),
            other => anyhow::bail!("{who}, session start: not rejected: {other:?}"),
        }
    }
    // The starter's tool start on the owner over the public WebSocket session → a validation
    // rejection too.
    let (graph, value) = no_stream_input()?.into_parts();
    let input = PublicTypedValue {
        value: encode_public_schema_value(&graph, &graph.root, &value, |_, _| {
            Err(PublicSchemaValueError::new(
                PublicErrorCode::UnsupportedValue,
                "no-stream takes no streams",
            ))
        })
        .map_err(|error| anyhow!("{error:?}"))?,
        graph,
    };
    let mut socket = PublicInvocationSocket::connect(deps, call.env().id, Some(starter)).await?;
    socket
        .send(&PublicClientMessage::ToolStart {
            attempt_id: Uuid::new_v4(),
            application: call.env().application_name.to_string(),
            environment: call.env().name.to_string(),
            idempotency_key: Uuid::new_v4().to_string(),
            tool_name: TOOL_NAME.to_string(),
            command_path: vec!["no-stream".to_string()],
            target: PublicNativeToolTarget::Agent {
                agent_id: call.owner(),
            },
            input: Box::new(input),
            stdin: false,
            stdout: false,
            stderr: false,
            env_overlay: BTreeMap::new(),
            version: INVOCATION_SESSION_VERSION,
        })
        .await?;
    match socket.receive().await? {
        PublicServerMessage::InvocationRejected { code, message, .. } => assert_eq!(
            code,
            PublicErrorCode::ValidationError,
            "starter, WebSocket tool start: {message}"
        ),
        other => anyhow::bail!("starter, WebSocket tool start: not rejected: {other:?}"),
    }

    // The refused delete left the invocation in place for its starter.
    let (status, body) = call
        .rest(starter, Method::GET, &format!("invocations/{id}"))
        .await?;
    assert_eq!(status, StatusCode::OK, "starter, get: {body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body)?["summary"]["invocationId"],
        id.as_str()
    );
    let (status, body) = call.lookup(starter, IDEMPOTENCY_KEY).await?;
    assert_eq!(status, StatusCode::OK, "starter, lookup: {body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body)?["invocations"][0]["invocationId"],
        id.as_str()
    );
    Ok(())
}

/// A caller with a user as its original principal, whose claims are large enough to put the
/// accepted request payload in blob storage, and a tool as its immediate principal.
fn caller_with_large_claims(env: &Environment) -> anyhow::Result<Caller> {
    Ok(Caller {
        original: Principal::User(UserPrincipal {
            pair: Pair::new("https://idp.example", "user-17"),
            authenticated_at: Timestamp::now_utc().rounded(),
            claims: Claims::from_json(
                json!({
                    "email": "private@example.com",
                    "groups": ["support"],
                    "padding": "x".repeat(1_100_000),
                })
                .to_string(),
            )?,
        }),
        immediate: Principal::Tool(ToolPrincipal {
            issuer: "https://golem.example".into(),
            environment_id: env.id,
            tool_name: "report".try_into().unwrap(),
        }),
        tokens: vec![
            TokenProvenance {
                id: Uuid::new_v4(),
                maker: Some(PrincipalRef::new(Pair::new(
                    "https://idp.example",
                    "maker-9",
                ))),
            },
            TokenProvenance {
                id: Uuid::new_v4(),
                maker: None,
            },
        ],
    })
}

/// Invokes `get_value` on `agent_id` through the internal gRPC API of the worker service as
/// `caller`, and returns the public invocation ID of the invocation.
async fn invoke_internally_as(
    deps: &EnvBasedTestDependencies,
    env: &Environment,
    agent_id: &OwnedAgentId,
    caller: &Caller,
) -> anyhow::Result<String> {
    let service = deps.worker_service();
    let mut grpc = WorkerServiceClient::connect(format!(
        "http://{}:{}",
        service.grpc_host(),
        service.gprc_port(),
    ))
    .await?;
    let response = grpc
        .invoke_agent(InvokeAgentRequest {
            target: Some(id_target(agent_id)),
            method_name: Some("get_value".into()),
            method_parameters: Some(
                data_value!()
                    .into_parts()
                    .1
                    .try_into()
                    .map_err(|e| anyhow!("{e:?}"))?,
            ),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            idempotency_key: Some(IdempotencyKey::fresh().into()),
            environment_id: Some(env.id.into()),
            caller: Some(caller.clone().into()),
            auth_ctx: Some(AuthCtx::system().into()),
            ..Default::default()
        })
        .await?
        .into_inner();
    let success = match response.result {
        Some(invoke_agent_response::Result::Success(success)) => success,
        other => anyhow::bail!("the internal invocation failed: {other:?}"),
    };
    Ok(format!(
        "{}.{}",
        agent_id.agent_id,
        Uuid::from(success.idempotency_key.unwrap())
    ))
}

/// The caller of an invocation shows its claims only to a reader with oplog access. The owner
/// reads the caller with hidden or shown claims as it asks. A viewer that may view the agent but
/// not its oplog reads the caller with hidden claims, and a shown-claims read is not found.
#[test]
#[timeout("6m")]
async fn invocation_caller_claims_require_an_oplog_viewer(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let viewer = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_rpc_rust_release")
        .store()
        .await?;
    let agent = user
        .start_agent(
            &component.id,
            agent_key!("RpcBlockingCounter", "rest-invocation-caller"),
        )
        .await?;
    let prefix = env_path(&user, &env);
    let grantee = viewer.account_email.as_str();
    share_permissions(
        &user,
        &viewer,
        "invocation-view-without-oplog",
        vec![
            format!("environment({prefix}) @ {grantee} : view :"),
            format!("component({prefix}/*) @ {grantee} : view : *"),
            format!("agent({prefix}/*/*) @ {grantee} : view : *"),
        ],
    )
    .await?;
    let recorded = caller_with_large_claims(&env)?;

    let invocation_id = invoke_internally_as(deps, &env, &agent, &recorded).await?;

    // The owner reads the caller with the claim visibility it asks for.
    let service = deps.worker_service();
    let client = service.invocation_http_client(&user.token).await;
    for (include, visibility) in [
        (None, ClaimVisibility::Hidden),
        (Some(&OplogInclude::Claims), ClaimVisibility::Shown),
    ] {
        let got = client
            .get_invocation(&env.id.0, &invocation_id, include)
            .await?;
        assert_eq!(got.caller, Some(PublicCaller::new(&recorded, visibility)));
    }

    // The viewer without oplog access reads the caller only with hidden claims.
    let client = service.invocation_http_client(&viewer.token).await;
    let hidden = client
        .get_invocation(&env.id.0, &invocation_id, None)
        .await?;
    assert_eq!(
        hidden.caller,
        Some(PublicCaller::new(&recorded, ClaimVisibility::Hidden))
    );
    // Invocation view permission does not authorize claims.
    assert_api_error(
        &client
            .get_invocation(&env.id.0, &invocation_id, Some(&OplogInclude::Claims))
            .await,
        404,
        error_code::INVOCATION_NOT_FOUND,
    );
    Ok(())
}

/// One agent that holds a completed, a waiting and a pending invocation, and the invocation
/// client of its user.
struct SeededInvocations {
    user: TestUserContext<EnvBasedTestDependencies>,
    env: Environment,
    agent: ParsedAgentKey,
    agent_id: OwnedAgentId,
    client: InvocationClientLive,
    /// The promise that the waiting invocation awaits.
    promise: PromiseId,
    completed: InvocationSummary,
    waiting: InvocationSummary,
    pending: InvocationSummary,
    /// The caller that the completed invocation records, as JSON; every seeded invocation has it.
    caller: serde_json::Value,
}

impl SeededInvocations {
    fn env_id(&self) -> Uuid {
        self.env.id.0
    }

    fn agent_uuid(&self) -> Uuid {
        self.agent_id.agent_id.0
    }
}

async fn seed_invocations(deps: &EnvBasedTestDependencies) -> anyhow::Result<SeededInvocations> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_rpc_rust_release")
        .store()
        .await?;
    let agent = agent_key!("RpcBlockingCounter", "rest-invocations");
    let agent_id = user.start_agent(&component.id, agent.clone()).await?;
    let agent_uuid = agent_id.agent_id.0;
    let env_id = env.id.0;
    let client = user
        .deps
        .worker_service()
        .invocation_http_client(&user.token)
        .await;

    // A completed invocation shows its state, operation and decoded result.
    user.invoke_and_await_agent(&component, &agent, "inc_by", data_value!(5u64))
        .await?;
    let value_key = IdempotencyKey::fresh();
    user.invoke_and_await_agent_with_key(
        &component,
        &agent,
        &value_key,
        "get_value",
        data_value!(),
    )
    .await?;
    let completed = lookup_one(&client, &env_id, &agent_uuid, &value_key).await?;
    assert_eq!(completed.state, InvocationState::Completed);
    assert_eq!(completed.kind, Some(InvocationKind::Method));
    assert_eq!(completed.operation.as_deref(), Some("get_value"));
    assert_eq!(completed.environment_id, env_id);
    let got = client
        .get_invocation(&env_id, &completed.invocation_id, None)
        .await?;
    assert_eq!(got.summary.invocation_id, completed.invocation_id);
    let caller = serde_json::to_value(got.caller.as_ref().unwrap())?;
    assert_eq!(caller["original"]["kind"], "account");
    assert_eq!(
        caller["original"]["accountId"],
        user.account_id.0.to_string()
    );
    assert_eq!(caller["immediate"], caller["original"]);
    let Some(InvocationOutcome::Method(method)) = got.result else {
        anyhow::bail!(
            "a completed method invocation has its result: {:?}",
            got.result
        );
    };
    let value = TypedSchemaValue::from(method.value);
    assert_eq!(
        <u64 as FromSchema>::from_value(value.value()).map_err(|e| anyhow!("{e}"))?,
        5
    );

    // A blocked invocation keeps the next one pending.
    let promise = user
        .invoke_and_await_agent(&component, &agent, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let waiting_key = IdempotencyKey::fresh();
    user.invoke_agent_with_key(
        &component,
        &agent,
        &waiting_key,
        "await_promise",
        data_value!(promise.clone()),
    )
    .await?;
    user.wait_for_status(&agent_id, AgentStatus::Suspended, ACCEPT_TIMEOUT)
        .await?;
    let pending_key = IdempotencyKey::fresh();
    user.invoke_agent_with_key(
        &component,
        &agent,
        &pending_key,
        "inc_by",
        data_value!(1u64),
    )
    .await?;
    let waiting = lookup_one(&client, &env_id, &agent_uuid, &waiting_key).await?;
    assert!(
        matches!(
            waiting.state,
            InvocationState::Running | InvocationState::Waiting
        ),
        "{waiting:?}"
    );
    let pending = lookup_one(&client, &env_id, &agent_uuid, &pending_key).await?;
    assert_eq!(pending.state, InvocationState::Pending);
    assert_eq!(pending.operation.as_deref(), Some("inc_by"));
    for summary in [&waiting, &pending] {
        let got = client
            .get_invocation(&env_id, &summary.invocation_id, None)
            .await?;
        assert_eq!(serde_json::to_value(got.caller.unwrap())?, caller);
    }

    Ok(SeededInvocations {
        user,
        env,
        agent,
        agent_id,
        client,
        promise,
        completed,
        waiting,
        pending,
        caller,
    })
}

/// Paging returns every invocation exactly once: the constructor run, inc_by, get_value,
/// create_promise, await_promise and the pending inc_by. Returns the listed invocations.
async fn check_paging(seeded: &SeededInvocations) -> anyhow::Result<Vec<InvocationSummary>> {
    let mut listed = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = list_invocations(
            &seeded.client,
            &seeded.env_id(),
            &seeded.agent_uuid(),
            ListQuery {
                page_size: Some(2),
                cursor: cursor.as_deref(),
                ..Default::default()
            },
        )
        .await?;
        assert!(page.invocations.len() <= 2);
        listed.extend(page.invocations);
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    let listed_ids = listed
        .iter()
        .map(|invocation| invocation.invocation_id.clone())
        .collect::<HashSet<_>>();
    assert_eq!(listed.len(), 6, "{listed:?}");
    assert_eq!(listed_ids.len(), 6);
    for expected in [&seeded.completed, &seeded.waiting, &seeded.pending] {
        assert!(listed_ids.contains(&expected.invocation_id));
    }
    assert!(
        listed
            .windows(2)
            .all(|pair| pair[0].changed_at >= pair[1].changed_at),
        "newest change first"
    );
    Ok(listed)
}

/// The state, kind, operation and change-time filters, and an invalid cursor.
async fn check_filters(
    seeded: &SeededInvocations,
    listed: &[InvocationSummary],
) -> anyhow::Result<()> {
    let (client, env_id, agent_uuid) = (&seeded.client, &seeded.env_id(), &seeded.agent_uuid());
    let only_pending = list_invocations(
        client,
        env_id,
        agent_uuid,
        ListQuery {
            states: Some(&[InvocationState::Pending]),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(
        only_pending
            .invocations
            .iter()
            .map(|invocation| invocation.invocation_id.clone())
            .collect::<Vec<_>>(),
        vec![seeded.pending.invocation_id.clone()]
    );
    let constructor = list_invocations(
        client,
        env_id,
        agent_uuid,
        ListQuery {
            kind: Some(InvocationKind::Constructor),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(constructor.invocations.len(), 1);
    assert_eq!(constructor.invocations[0].operation, None);
    let inc_by = list_invocations(
        client,
        env_id,
        agent_uuid,
        ListQuery {
            operation: Some("inc_by"),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(inc_by.invocations.len(), 2);
    // `since` and `until` are inclusive bounds on the last change.
    let bound = seeded.completed.changed_at;
    for (since, until) in [
        (Some(bound), None),
        (None, Some(bound)),
        (Some(bound), Some(bound)),
    ] {
        let page = list_invocations(
            client,
            env_id,
            agent_uuid,
            ListQuery {
                since,
                until,
                ..Default::default()
            },
        )
        .await?;
        let expected = listed
            .iter()
            .filter(|invocation| {
                since.is_none_or(|since| invocation.changed_at >= since)
                    && until.is_none_or(|until| invocation.changed_at <= until)
            })
            .map(|invocation| invocation.invocation_id.clone())
            .collect::<HashSet<_>>();
        assert!(expected.contains(&seeded.completed.invocation_id));
        assert_eq!(
            page.invocations
                .iter()
                .map(|invocation| invocation.invocation_id.clone())
                .collect::<HashSet<_>>(),
            expected,
            "since {since:?}, until {until:?}"
        );
    }
    assert_api_error(
        &list_invocations(
            client,
            env_id,
            agent_uuid,
            ListQuery {
                cursor: Some("not-a-cursor"),
                ..Default::default()
            },
        )
        .await,
        400,
        error_code::VALIDATION_ERROR,
    );
    Ok(())
}

/// An awaited call whose pending invocation is cancelled ends with 409 invocation-cancelled.
async fn check_cancel_of_awaited_call(seeded: &SeededInvocations) -> anyhow::Result<()> {
    let (client, env_id, agent_uuid) = (&seeded.client, seeded.env_id(), seeded.agent_uuid());
    let awaited_key = IdempotencyKey::fresh();
    let agent_client = seeded
        .user
        .deps
        .worker_service()
        .agent_http_client(&seeded.user.token)
        .await;
    let request = AgentInvocationRequest {
        agent_id: Some(agent_uuid),
        parameters: None,
        method: "inc_by".to_string(),
        method_parameters: ExternalSchemaValue::try_from(data_value!(10u64).into_parts().1)
            .map_err(anyhow::Error::msg)?,
        mode: AgentInvocationMode::Await,
        schedule_at: None,
        expected_fingerprint: None,
    };
    let agent_type_name = seeded.agent.agent_type.0.clone();
    let awaited = {
        let awaited_key = awaited_key.value.clone();
        tokio::spawn(async move {
            agent_client
                .invoke_agent(&env_id, &agent_type_name, Some(&awaited_key), &request)
                .await
                .map(|_| ())
        })
    };
    // A failed lookup means the call is not accepted yet.
    let awaited_pending = within(
        ACCEPT_TIMEOUT,
        "the awaited call to be accepted",
        poll_until(
            ACCEPT_TIMEOUT,
            LOOKUP_POLL,
            "the awaited call to be accepted",
            || async {
                let found = client
                    .lookup_invocations(
                        &env_id,
                        Some(&agent_uuid),
                        None,
                        None,
                        None,
                        &awaited_key.value,
                    )
                    .await;
                Ok(match found {
                    Ok(mut found) => Ok(found.invocations.remove(0)),
                    Err(error) => Err(format!("{error:?}")),
                })
            },
        ),
    )
    .await??;
    assert_eq!(awaited_pending.state, InvocationState::Pending);
    let cancelled = client
        .cancel_invocation(&env_id, &awaited_pending.invocation_id)
        .await?;
    assert_eq!(cancelled.state, InvocationState::Cancelled);
    match awaited.await? {
        Err(golem_client::Error::Item(AgentError::Error409(body))) => {
            assert_eq!(body.code, error_code::INVOCATION_CANCELLED);
        }
        other => anyhow::bail!("expected 409 invocation-cancelled, got {other:?}"),
    }
    Ok(())
}

/// Cancelling a pending invocation makes it cancelled, and cancelling it again keeps the state.
/// A completed invocation stays completed, and a started invocation records a cancel request.
async fn check_cancel_states(seeded: &SeededInvocations) -> anyhow::Result<()> {
    let (client, env_id) = (&seeded.client, &seeded.env_id());
    let cancelled = client
        .cancel_invocation(env_id, &seeded.pending.invocation_id)
        .await?;
    assert_eq!(cancelled.state, InvocationState::Cancelled);
    let cancelled = client
        .get_invocation(env_id, &seeded.pending.invocation_id, None)
        .await?;
    assert_eq!(cancelled.summary.state, InvocationState::Cancelled);
    assert_eq!(
        serde_json::to_value(cancelled.caller.unwrap())?,
        seeded.caller
    );
    assert_eq!(
        client
            .cancel_invocation(env_id, &seeded.pending.invocation_id)
            .await?
            .state,
        InvocationState::Cancelled
    );
    let after_completion = client
        .cancel_invocation(env_id, &seeded.completed.invocation_id)
        .await?;
    assert_eq!(after_completion.state, InvocationState::Completed);
    assert!(!after_completion.cancel_requested);

    // A started invocation records a cancel request and answers `202`. It keeps its state: a
    // request is a flag, and the waiting method, which ignores it, completes later.
    let worker_service = seeded.user.deps.worker_service();
    let http = worker_service.base_http_client().await;
    let response = http
        .post(format!(
            "http://{}:{}/v1/runtime/envs/{env_id}/invocations/{}/cancel",
            worker_service.http_host(),
            worker_service.http_port(),
            seeded.waiting.invocation_id,
        ))
        .bearer_auth(seeded.user.token.secret())
        .send()
        .await?;
    assert_eq!(response.status().as_u16(), 202);
    let requested: InvocationSummary = response.json().await?;
    assert!(matches!(
        requested.state,
        InvocationState::Running | InvocationState::Waiting
    ));
    assert!(requested.cancel_requested);
    for _ in 0..2 {
        match client
            .cancel_invocation(env_id, &seeded.waiting.invocation_id)
            .await
        {
            Ok(requested) => {
                assert!(
                    matches!(
                        requested.state,
                        InvocationState::Running | InvocationState::Waiting
                    ),
                    "{requested:?}"
                );
                assert!(requested.cancel_requested);
            }
            other => anyhow::bail!("expected 202 with the requested invocation, got {other:?}"),
        }
    }
    let requested = client
        .get_invocation(env_id, &seeded.waiting.invocation_id, None)
        .await?
        .summary;
    assert!(requested.cancel_requested);
    Ok(())
}

/// The ID resolves only in its agent's environment, unknown IDs and keys are not found, and
/// another account without a grant on the environment is forbidden.
async fn check_resolution_and_access(
    deps: &EnvBasedTestDependencies,
    seeded: &SeededInvocations,
) -> anyhow::Result<()> {
    let (client, env_id, agent_uuid) = (&seeded.client, &seeded.env_id(), &seeded.agent_uuid());
    let waiting_id = &seeded.waiting.invocation_id;
    let (_, other_env) = seeded.user.app_and_env().await?;
    assert_api_error(
        &client
            .get_invocation(&other_env.id.0, waiting_id, None)
            .await,
        404,
        error_code::AGENT_NOT_FOUND,
    );
    // An environment that the caller cannot view, including a missing one, gives the answer of an
    // unknown invocation, the target that the request names (5.3 Rule 21).
    assert_api_error(
        &client
            .get_invocation(&Uuid::new_v4(), waiting_id, None)
            .await,
        404,
        error_code::INVOCATION_NOT_FOUND,
    );
    assert_api_error(
        &client
            .get_invocation(
                env_id,
                &format!("{}.{}", seeded.agent_id.agent_id, Uuid::new_v4()),
                None,
            )
            .await,
        404,
        error_code::INVOCATION_NOT_FOUND,
    );
    assert_api_error(
        &client
            .lookup_invocations(env_id, Some(agent_uuid), None, None, None, "unused-key")
            .await,
        404,
        error_code::INVOCATION_NOT_FOUND,
    );
    assert_api_error(
        &client
            .get_invocation(env_id, "not-an-invocation-id", None)
            .await,
        400,
        error_code::VALIDATION_ERROR,
    );

    // Another account without a grant on the environment gets the answer of an unknown invocation
    // (5.3 Rule 21), so it cannot tell that the invocation or its agent exists.
    let other = deps.user().await?;
    let other_client = other
        .deps
        .worker_service()
        .invocation_http_client(&other.token)
        .await;
    assert_api_error(
        &other_client.get_invocation(env_id, waiting_id, None).await,
        404,
        error_code::INVOCATION_NOT_FOUND,
    );
    Ok(())
}

/// Exercises get, list, lookup and cancel of the environment-scoped invocation API on one agent
/// that holds a completed, a waiting and a pending invocation.
#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn invocation_api_reads_and_cancels_invocations(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let seeded = seed_invocations(deps).await?;
    let listed = check_paging(&seeded).await?;
    check_filters(&seeded, &listed).await?;
    check_cancel_of_awaited_call(&seeded).await?;
    check_cancel_states(&seeded).await?;
    check_resolution_and_access(deps, &seeded).await?;

    seeded
        .user
        .complete_promise(&seeded.env.id, &seeded.promise, Vec::new())
        .await?;
    Ok(())
}

/// The invoke endpoint returns `Golem-Invocation-Id` and `Golem-Environment-Id`, and the
/// invocation ID resolves as a percent-encoded path segment. The removed `DELETE` route is gone.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn invoke_returns_invocation_headers_that_resolve(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_rpc_rust_release")
        .store()
        .await?;
    let agent = agent_key!("RpcBlockingCounter", "headers \"a/b\" 雪");
    let agent_id = user.start_agent(&component.id, agent.clone()).await?;

    let worker_service = user.deps.worker_service();
    let base = format!(
        "http://{}:{}",
        worker_service.http_host(),
        worker_service.http_port()
    );
    let http = worker_service.base_http_client().await;
    let request = serde_json::json!({
        "agentId": agent_id.agent_id,
        "method": "inc_by",
        "methodParameters": ExternalSchemaValue::try_from(data_value!(3u64).into_parts().1)
            .map_err(anyhow::Error::msg)?,
        "mode": "await",
    });
    let response = http
        .post(format!(
            "{base}/v1/runtime/envs/{}/agent-types/{}/invoke",
            env.id.0, agent.agent_type.0
        ))
        .bearer_auth(user.token.secret())
        .json(&request)
        .send()
        .await?;
    assert_eq!(response.status().as_u16(), 200);
    let header = |name: &str| -> anyhow::Result<String> {
        Ok(response
            .headers()
            .get(name)
            .ok_or_else(|| anyhow!("missing {name}"))?
            .to_str()?
            .to_string())
    };
    let invocation_id = header("Golem-Invocation-Id")?;
    assert_eq!(header("Golem-Environment-Id")?, env.id.0.to_string());
    assert!(invocation_id.starts_with(&format!("{}.", agent_id.agent_id)));

    let got = http
        .get(format!(
            "{base}/v1/runtime/envs/{}/invocations/{invocation_id}",
            env.id.0
        ))
        .bearer_auth(user.token.secret())
        .send()
        .await?;
    assert_eq!(got.status().as_u16(), 200);
    let got: serde_json::Value = got.json().await?;
    assert_eq!(got["summary"]["invocationId"], invocation_id);
    assert_eq!(got["summary"]["state"], "completed");
    assert_eq!(got["caller"]["original"]["kind"], "account");
    assert_eq!(got["caller"]["original"], got["caller"]["immediate"]);
    let invalid_include = http
        .get(format!(
            "{base}/v1/runtime/envs/{}/invocations/{invocation_id}?include=all",
            env.id.0
        ))
        .bearer_auth(user.token.secret())
        .send()
        .await?;
    assert_eq!(invalid_include.status().as_u16(), 400);

    let removed = http
        .delete(format!(
            "{base}/v1/runtime/envs/{}/agents/{}/invocations/{}",
            env.id.0,
            agent_id.agent_id,
            Uuid::new_v4()
        ))
        .bearer_auth(user.token.secret())
        .send()
        .await?;
    assert!(
        matches!(removed.status().as_u16(), 404 | 405),
        "the cancel-by-key route is removed: {}",
        removed.status()
    );
    Ok(())
}

/// An invocation whose background work fails the agent after the result keeps the result. A
/// same-key REST invoke answers 200 with the recorded result and `backgroundFailure`, and the
/// invocation API shows `background-failed` with both the result and the error.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_background_failure_keeps_the_recorded_result(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_sdk_rust_release")
        .store()
        .await?;
    let agent = agent_key!("BackgroundWork", "rest-background-failure");
    let agent_id = user.start_agent(&component.id, agent.clone()).await?;
    let env_id = env.id.0;
    let client = user
        .deps
        .worker_service()
        .invocation_http_client(&user.token)
        .await;

    let release = user
        .invoke_and_await_agent(&component, &agent, "create_release", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let key = IdempotencyKey::fresh();
    let first = user
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key,
            "trap_after_release",
            data_value!(release.clone()),
        )
        .await?;
    assert_eq!(first.background_failure(), None);
    assert_eq!(first.into_typed::<String>()?, "returned");
    user.complete_promise(&env.id, &release, vec![1]).await?;
    user.wait_for_status(&agent_id, AgentStatus::Failed, FAIL_TIMEOUT)
        .await?;

    let again = user
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key,
            "trap_after_release",
            data_value!(release.clone()),
        )
        .await?;
    let failure = again.background_failure().map(str::to_string);
    assert!(
        failure
            .as_deref()
            .is_some_and(|failure| failure.contains("background work trapped after the result")),
        "the same key reports the background failure: {failure:?}"
    );
    assert_eq!(again.into_typed::<String>()?, "returned");

    let summary = lookup_one(&client, &env_id, &agent_id.agent_id.0, &key).await?;
    assert_eq!(summary.state, InvocationState::BackgroundFailed);
    let got = client
        .get_invocation(&env_id, &summary.invocation_id, None)
        .await?;
    assert_eq!(got.summary.state, InvocationState::BackgroundFailed);
    let Some(InvocationOutcome::BackgroundFailure(outcome)) = got.result else {
        anyhow::bail!(
            "a background-failed invocation has its result and its error: {:?}",
            got.result
        );
    };
    let value = TypedSchemaValue::from(
        outcome
            .value
            .ok_or_else(|| anyhow!("the background failure keeps the method result"))?,
    );
    assert_eq!(
        <String as FromSchema>::from_value(value.value()).map_err(|e| anyhow!("{e}"))?,
        "returned"
    );
    assert!(
        outcome
            .error
            .contains("background work trapped after the result"),
        "the outcome names the background failure: {}",
        outcome.error
    );
    Ok(())
}
