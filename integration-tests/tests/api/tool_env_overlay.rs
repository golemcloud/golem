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

use async_trait::async_trait;
use golem_client::api::{AgentClient, InvocationClient};
use golem_client::invocation_session::{
    InvocationSession, InvocationSessionRequestProvider, InvocationSessionStateSnapshot,
    ReconnectPolicy, SessionTransportError, drive_native_tool_session,
};
use golem_client::model::{
    InvocationOutcome, InvocationToolResult, NativeToolInvocationMode, NativeToolInvocationRequest,
    NativeToolResult,
};
use golem_common::agent_key;
use golem_common::base_model::api::error_code;
use golem_common::model::agent::{OwnedAgentId, RevertToOplogIndex, RevertWorkerTarget};
use golem_common::model::application::Application;
use golem_common::model::auth::TokenSecret;
use golem_common::model::environment::Environment;
use golem_common::model::invocation_session_public::{
    INVOCATION_SESSION_VERSION, PublicClientMessage, PublicErrorCode, PublicInvocationResult,
    PublicNativeToolTarget, PublicTypedValue,
};
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_common::model::{AgentId, IdempotencyKey, OwnedInvocationId};
use golem_common::schema::public_json::{
    PublicSchemaValueError, PublicStreamReferencePolicy, decode_public_schema_value,
    encode_public_schema_value,
};
use golem_common::schema::{
    ExternalTypedSchemaValue, FromSchema, IntoSchema, IntoTypedSchemaValue, TypedSchemaValue,
};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::api_error::assert_api_error;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;

inherit_test_dep!(EnvBasedTestDependencies);

const PROBE: &str = "env-overlay-probe";
const OBSERVE: &str = "observe";
const OWNER_TERM: &str = "owner-term";
/// How long a test waits for a reverted agent to finish the invocation that the cut keeps.
const REVERT_RERUN_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(IntoSchema)]
struct ProbeInput {}

#[derive(Debug, PartialEq, Eq, FromSchema)]
struct EnvOverlayObservation {
    term: Option<String>,
    columns: Option<String>,
    lines: Option<String>,
    golem_agent_id: Option<String>,
}

struct SessionRequest {
    url: String,
    token: TokenSecret,
}

#[async_trait]
impl InvocationSessionRequestProvider for SessionRequest {
    async fn request(
        &self,
    ) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, SessionTransportError> {
        let mut request = self
            .url
            .as_str()
            .into_client_request()
            .map_err(SessionTransportError::Request)?;
        request.headers_mut().insert(
            AUTHORIZATION,
            format!("Bearer {}", self.token.secret())
                .parse()
                .map_err(|error| SessionTransportError::RequestProvider(format!("{error}")))?,
        );
        Ok(request)
    }
}

fn overlay(entries: &[(&str, &str)]) -> HashMap<String, String> {
    entries
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

fn empty_input() -> anyhow::Result<TypedSchemaValue> {
    Ok(ProbeInput {}.into_typed_schema_value()?)
}

fn public_empty_input() -> anyhow::Result<PublicTypedValue> {
    let (graph, value) = empty_input()?.into_parts();
    let value = encode_public_schema_value(&graph, &graph.root, &value, |_, _| {
        Err(PublicSchemaValueError::new(
            PublicErrorCode::UnsupportedValue,
            "env-overlay-probe takes no streams",
        ))
    })
    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    Ok(PublicTypedValue { graph, value })
}

fn rest_observation(result: Option<NativeToolResult>) -> anyhow::Result<EnvOverlayObservation> {
    let Some(NativeToolResult::Success(success)) = result else {
        anyhow::bail!("expected a successful env-overlay-probe result, got {result:?}");
    };
    let value = success
        .result
        .ok_or_else(|| anyhow::anyhow!("env-overlay-probe returned no value"))?
        .into_inner()
        .into_parts()
        .1;
    EnvOverlayObservation::from_value(&value).map_err(|error| anyhow::anyhow!("{error:?}"))
}

fn session_observation(result: PublicInvocationResult) -> anyhow::Result<EnvOverlayObservation> {
    let PublicInvocationResult::ToolSuccess {
        result: Some(PublicTypedValue { graph, value }),
    } = result
    else {
        anyhow::bail!("expected a successful env-overlay-probe result, got {result:?}");
    };
    let value = decode_public_schema_value(
        &graph,
        &graph.root,
        &value,
        PublicStreamReferencePolicy::None,
        |_, _| {
            Err(PublicSchemaValueError::new(
                PublicErrorCode::UnsupportedValue,
                "env-overlay-probe returns no streams",
            ))
        },
    )
    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    EnvOverlayObservation::from_value(&value).map_err(|error| anyhow::anyhow!("{error:?}"))
}

struct HostedProbe {
    user: TestUserContext<EnvBasedTestDependencies>,
    app: Application,
    env: Environment,
    agent: AgentId,
}

impl HostedProbe {
    async fn deploy(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let user = deps.user().await?;
        let (app, env) = user.app_and_env().await?;
        let caller = user
            .component(&env.id, "golem_it_tool_streaming_rust_caller_release")
            .name("golem-it:tool-streaming-rust-caller")
            .store()
            .await?;
        user.component(&env.id, "golem_it_tool_streaming_rust_provider_release")
            .name("golem-it:tool-streaming-rust-provider")
            .with_tool_agent_binding(PROBE, "EnvOverlayCaller")?
            .store()
            .await?;

        let agent = user
            .start_agent_with(
                &caller.id,
                agent_key!("EnvOverlayCaller", "env-overlay-integration"),
                HashMap::from([("TERM".to_string(), OWNER_TERM.to_string())]),
                Vec::new(),
            )
            .await?
            .agent_id;
        Ok(Self {
            user,
            app,
            env,
            agent,
        })
    }

    async fn read_invocation(
        &self,
        deps: &EnvBasedTestDependencies,
        id: &str,
    ) -> anyhow::Result<EnvOverlayObservation> {
        let invocations = deps
            .worker_service()
            .invocation_http_client(&self.user.token)
            .await;
        let invocation = invocations.get_invocation(&self.env.id.0, id, None).await?;
        let Some(InvocationOutcome::Tool(InvocationToolResult { result })) = invocation.result
        else {
            anyhow::bail!(
                "expected a tool result for {id}, got {:?}",
                invocation.result
            );
        };
        rest_observation(Some(result))
    }
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn rest_tool_env_overlay_is_fixed_at_start(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = HostedProbe::deploy(deps).await?;
    let HostedProbe {
        user, env, agent, ..
    } = &fixture;
    let client = deps.worker_service().agent_http_client(&user.token).await;
    let input = ExternalTypedSchemaValue::try_from(empty_input()?).map_err(anyhow::Error::msg)?;
    let rest_request = |env_overlay| NativeToolInvocationRequest {
        agent_id: Some(agent.as_uuid()),
        tool_name: PROBE.to_string(),
        command_path: vec![OBSERVE.to_string()],
        input: Some(input.clone()),
        mode: NativeToolInvocationMode::Await,
        schedule_at: None,
        env_overlay: Some(env_overlay),
    };
    let rest_key = IdempotencyKey::fresh();
    let rest = client
        .invoke_tool(
            &env.id.0,
            Some(&rest_key.value),
            &rest_request(overlay(&[
                ("TERM", "xterm-256color"),
                ("COLUMNS", "132"),
                ("GOLEM_AGENT_ID", "spoofed"),
            ])),
        )
        .await?;
    let changed = client
        .invoke_tool(
            &env.id.0,
            Some(&rest_key.value),
            &rest_request(overlay(&[("COLUMNS", "80")])),
        )
        .await;
    let stored = fixture.read_invocation(deps, &rest.invocation_id).await?;

    let expected_rest = EnvOverlayObservation {
        term: Some("xterm-256color".to_string()),
        columns: Some("132".to_string()),
        lines: None,
        golem_agent_id: Some(agent.to_string()),
    };
    assert_eq!(rest_observation(rest.result)?, expected_rest);
    assert_api_error(&changed, 422, error_code::IDEMPOTENCY_CONFLICT);
    assert_eq!(
        stored, expected_rest,
        "a same-key conflict does not change the recorded result"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn websocket_tool_env_overlay_reaches_hosted_body(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = HostedProbe::deploy(deps).await?;
    let HostedProbe {
        user,
        app,
        env,
        agent,
    } = &fixture;
    let worker_service = deps.worker_service();
    let session_key = IdempotencyKey::fresh();
    let session = InvocationSession::open(
        Arc::new(SessionRequest {
            url: format!(
                "ws://{}:{}/v1/runtime/envs/{}/invoke-agent-session",
                worker_service.http_host(),
                worker_service.http_port(),
                env.id
            ),
            token: user.token.clone(),
        }),
        None,
        ReconnectPolicy::Unlimited,
        InvocationSessionStateSnapshot {
            delivered_output_cursors: BTreeMap::new(),
            stable_stream_bindings: BTreeMap::new(),
            pending_operation: Some(PublicClientMessage::ToolStart {
                attempt_id: uuid::Uuid::new_v4(),
                application: app.name.to_string(),
                environment: env.name.to_string(),
                idempotency_key: session_key.value.clone(),
                tool_name: PROBE.to_string(),
                command_path: vec![OBSERVE.to_string()],
                target: PublicNativeToolTarget::Agent { agent_id: *agent },
                input: Box::new(public_empty_input()?),
                stdin: false,
                stdout: false,
                stderr: false,
                env_overlay: BTreeMap::from([
                    ("COLUMNS".to_string(), "99".to_string()),
                    ("LINES".to_string(), "40".to_string()),
                ]),
                version: INVOCATION_SESSION_VERSION,
            }),
            session_token: None,
            accepted_invocation: None,
        },
        false,
        Arc::new(()),
    )
    .await?;
    let deliveries = session.delivery_tracker();
    let result = drive_native_tool_session(
        session,
        None::<tokio::io::Empty>,
        &mut tokio::io::sink(),
        &mut tokio::io::sink(),
    )
    .await?;
    let accepted = deliveries
        .snapshot()
        .accepted_invocation
        .ok_or_else(|| anyhow::anyhow!("the tool session ended without an acceptance"))?;
    let stored = fixture.read_invocation(deps, &accepted.to_string()).await?;

    let expected_session = EnvOverlayObservation {
        term: Some(OWNER_TERM.to_string()),
        columns: Some("99".to_string()),
        lines: Some("40".to_string()),
        golem_agent_id: Some(agent.to_string()),
    };
    assert_eq!(session_observation(result)?, expected_session);
    assert_eq!(stored, expected_session);
    Ok(())
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_revert_inside_a_tool_invocation_runs_it_again_with_its_overlay(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = HostedProbe::deploy(deps).await?;
    let HostedProbe {
        user, env, agent, ..
    } = &fixture;
    let agent_id = OwnedAgentId::new(env.id, agent);
    let client = deps.worker_service().agent_http_client(&user.token).await;
    let input = ExternalTypedSchemaValue::try_from(empty_input()?).map_err(anyhow::Error::msg)?;
    let response = client
        .invoke_tool(
            &env.id.0,
            Some(&IdempotencyKey::fresh().value),
            &NativeToolInvocationRequest {
                agent_id: Some(agent.as_uuid()),
                tool_name: PROBE.to_string(),
                command_path: vec![OBSERVE.to_string()],
                input: Some(input),
                mode: NativeToolInvocationMode::Await,
                schedule_at: None,
                env_overlay: Some(overlay(&[("COLUMNS", "132")])),
            },
        )
        .await?;
    let expected = EnvOverlayObservation {
        term: Some(OWNER_TERM.to_string()),
        columns: Some("132".to_string()),
        lines: None,
        golem_agent_id: Some(agent.to_string()),
    };

    // The run before the revert sees the overlay of its request.
    assert_eq!(rest_observation(response.result)?, expected);

    let invocation_id = response
        .invocation_id
        .parse::<OwnedInvocationId>()
        .map_err(anyhow::Error::msg)?
        .id();
    let started = user
        .get_oplog(&agent_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(params)
                if params.invocation_id == invocation_id)
        })
        .ok_or_else(|| anyhow::anyhow!("the tool invocation has no AgentInvocationStarted"))?
        .oplog_index;

    // The cut keeps the start of the tool invocation and drops its body.
    user.revert(
        &agent_id,
        RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
            last_oplog_index: started,
        }),
    )
    .await?;

    // The agent continues the surviving invocation without another request.
    user.wait_for_oplog(
        &agent_id,
        REVERT_RERUN_TIMEOUT,
        "the tool invocation to finish again after the revert",
        |oplog| {
            oplog
                .iter()
                .skip_while(|entry| !matches!(entry.entry, PublicOplogEntry::Revert(_)))
                .any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(params)
                        if params.invocation_id == invocation_id)
                })
        },
    )
    .await?;

    // The run after the revert sees the overlay of the original request.
    assert_eq!(
        fixture
            .read_invocation(deps, &response.invocation_id)
            .await?,
        expected
    );
    Ok(())
}
