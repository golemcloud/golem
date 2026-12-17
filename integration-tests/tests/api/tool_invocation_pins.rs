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

//! A tool invocation on an agent can name the incarnation of the agent that it must run on.

use crate::api::tool_env_overlay::{
    EnvOverlayObservation, HostedProbe, OBSERVE, OWNER_TERM, PROBE, empty_input,
    public_empty_input, rest_observation,
};
use golem_client::api::AgentClient;
use golem_client::model::{NativeToolInvocationMode, NativeToolInvocationRequest};
use golem_common::base_model::api::error_code;
use golem_common::model::agent::OwnedAgentId;
use golem_common::model::invocation_session_public::{
    INVOCATION_SESSION_VERSION, PublicClientMessage, PublicErrorCode, PublicNativeToolTarget,
    PublicServerMessage,
};
use golem_common::model::oplog::{OplogIndex, PublicAgentInvocation, PublicOplogEntry};
use golem_common::model::{AgentFingerprint, IdempotencyKey};
use golem_common::schema::ExternalTypedSchemaValue;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::oplog::OplogView;
use integration_tests::api_error::assert_api_error;
use integration_tests::public_session::PublicInvocationSocket;
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(EnvBasedTestDependencies);

/// The probe's agent after it was deleted and started again with the same ID.
struct Recreated {
    probe: HostedProbe,
    agent: OwnedAgentId,
    stale: AgentFingerprint,
    current: AgentFingerprint,
}

impl Recreated {
    async fn deploy(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let probe = HostedProbe::deploy(deps).await?;
        let agent = OwnedAgentId::new(probe.env.id, &probe.agent);
        let stale = probe.user.get_worker_metadata(&agent).await?.fingerprint;
        probe.user.delete_worker(&agent).await?;
        let recreated = HostedProbe::start_agent(&probe.user, &probe.caller).await?;
        assert_eq!(
            recreated, probe.agent,
            "the recreated agent has the same ID"
        );
        let current = probe.user.get_worker_metadata(&agent).await?.fingerprint;
        assert_ne!(current, stale, "the recreated agent is a new incarnation");
        Ok(Self {
            probe,
            agent,
            stale,
            current,
        })
    }

    fn rest_request(
        &self,
        expected_fingerprint: AgentFingerprint,
    ) -> anyhow::Result<NativeToolInvocationRequest> {
        Ok(NativeToolInvocationRequest {
            agent_id: Some(self.probe.agent.as_uuid()),
            component_id: None,
            tool_name: PROBE.to_string(),
            command_path: vec![OBSERVE.to_string()],
            input: Some(
                ExternalTypedSchemaValue::try_from(empty_input()?).map_err(anyhow::Error::msg)?,
            ),
            mode: NativeToolInvocationMode::Await,
            schedule_at: None,
            expected_fingerprint: Some(expected_fingerprint.0),
            env_overlay: None,
        })
    }

    fn session_start(
        &self,
        expected_fingerprint: AgentFingerprint,
    ) -> anyhow::Result<PublicClientMessage> {
        Ok(PublicClientMessage::ToolStart {
            attempt_id: uuid::Uuid::new_v4(),
            application: self.probe.app.name.to_string(),
            environment: self.probe.env.name.to_string(),
            idempotency_key: IdempotencyKey::fresh().value,
            tool_name: PROBE.to_string(),
            command_path: vec![OBSERVE.to_string()],
            target: PublicNativeToolTarget::Agent {
                agent_id: self.probe.agent,
                expected_fingerprint: Some(expected_fingerprint),
            },
            input: Box::new(public_empty_input()?),
            stdin: false,
            stdout: false,
            stderr: false,
            env_overlay: Default::default(),
            version: INVOCATION_SESSION_VERSION,
        })
    }

    /// The tool invocations that the current incarnation started.
    async fn tool_starts(&self) -> anyhow::Result<usize> {
        let oplog = self
            .probe
            .user
            .get_oplog(&self.agent, OplogIndex::INITIAL)
            .await?;
        Ok(oplog
            .invocation_starts()
            .into_iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(start)
                        if matches!(start.invocation, PublicAgentInvocation::ExternalTool(_))
                )
            })
            .count())
    }
}

#[test]
#[timeout("4m")]
async fn rest_tool_invocation_with_a_stale_fingerprint_is_not_found_and_runs_nothing(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = Recreated::deploy(deps).await?;
    let client = deps
        .worker_service()
        .agent_http_client(&fixture.probe.user.token)
        .await;

    let stale = client
        .invoke_tool(
            &fixture.probe.env.id.0,
            Some(&IdempotencyKey::fresh().value),
            &fixture.rest_request(fixture.stale)?,
        )
        .await;
    let stale_starts = fixture.tool_starts().await?;
    let fresh_owner = client
        .invoke_tool(
            &fixture.probe.env.id.0,
            Some(&IdempotencyKey::fresh().value),
            &NativeToolInvocationRequest {
                agent_id: None,
                component_id: Some(fixture.probe.caller.0),
                ..fixture.rest_request(fixture.current)?
            },
        )
        .await;
    let current = client
        .invoke_tool(
            &fixture.probe.env.id.0,
            Some(&IdempotencyKey::fresh().value),
            &fixture.rest_request(fixture.current)?,
        )
        .await?;

    assert_api_error(&stale, 404, error_code::AGENT_NOT_FOUND);
    assert_api_error(&fresh_owner, 400, error_code::TYPE_CHECKER_ERROR);
    assert_eq!(
        stale_starts, 0,
        "a request for the old incarnation starts nothing on the new one"
    );
    assert_eq!(
        rest_observation(current.result)?,
        EnvOverlayObservation {
            term: Some(OWNER_TERM.to_string()),
            columns: None,
            lines: None,
            golem_agent_id: Some(fixture.probe.agent.to_string()),
        },
        "the current fingerprint runs the tool"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn session_tool_start_with_a_stale_fingerprint_is_not_found_and_runs_nothing(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = Recreated::deploy(deps).await?;
    let token = &fixture.probe.user.token;
    let environment_id = fixture.probe.env.id;

    let stale = PublicInvocationSocket::run_to_terminal(
        deps,
        environment_id,
        token,
        fixture.session_start(fixture.stale)?,
    )
    .await?;
    let stale_starts = fixture.tool_starts().await?;
    let current = PublicInvocationSocket::run_to_terminal(
        deps,
        environment_id,
        token,
        fixture.session_start(fixture.current)?,
    )
    .await?;

    assert!(
        matches!(
            &stale[..],
            [PublicServerMessage::InvocationRejected {
                code: PublicErrorCode::NotFound,
                ..
            }]
        ),
        "a start for the old incarnation is not found: {stale:?}"
    );
    assert_eq!(
        stale_starts, 0,
        "a start for the old incarnation starts nothing on the new one"
    );
    assert!(
        matches!(
            current.last(),
            Some(PublicServerMessage::InvocationFinished { .. })
        ),
        "the current fingerprint runs the tool: {current:?}"
    );
    Ok(())
}
