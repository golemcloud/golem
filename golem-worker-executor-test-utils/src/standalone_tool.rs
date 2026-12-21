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

use crate::{TestWorkerExecutor, callers};
use golem_api_grpc::proto::golem::worker::{
    AgentInvocationMode, ExternalToolInvocation, InvocationSessionResult, InvocationStart,
    invocation_response, invocation_session_completion::Outcome,
};
use golem_common::model::component::ComponentDto;
use golem_common::model::tool::ToolName;
use golem_common::model::type_id::TypeId;
use golem_common::model::{
    AgentId, IdempotencyKey, InvocationId, InvocationRequestKey, OwnedAgentId,
    StandaloneToolInvocation,
};
use golem_common::schema::TypedSchemaValue;
use golem_test_framework::dsl::invocation_session::{InvocationSession, id_target};
use golem_worker_executor::services::environment_state::ToolActivationOutcome;
use golem_worker_executor::services::{HasEnvironmentStateService, HasWorkerService};
use uuid::Uuid;

/// A standalone call and its derived public identity. Construction pins the admitted activation;
/// dispatch and retries preserve it. The protobuf remains available for tests that deliberately
/// send a conflicting or invalid request.
pub struct StandaloneToolCall {
    pub owned: OwnedAgentId,
    pub invocation_id: InvocationId,
    pub request: InvocationStart,
}

impl TestWorkerExecutor {
    pub async fn standalone_tool(
        &self,
        component: &ComponentDto,
        type_id: TypeId,
        tool: &str,
        command: &str,
        key: &IdempotencyKey,
        input: TypedSchemaValue,
    ) -> anyhow::Result<StandaloneToolCall> {
        let environment_id = component.environment_id;
        let account_id = component.account_id;
        let tool_name = ToolName::try_from(tool).map_err(anyhow::Error::msg)?;
        let scope = self.idempotency_scope();
        let invocation_id = StandaloneToolInvocation::unique_part(
            environment_id,
            &tool_name,
            scope.clone(),
            command,
            Some(key),
        );
        let owned = OwnedAgentId::new(
            environment_id,
            &AgentId::standalone_tool_invocation(environment_id, type_id, invocation_id),
        );
        let services = self
            .services
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the test service graph is not captured"))?;
        let admitted = match services.worker_service().get(&owned).await? {
            Some(metadata) => {
                let pin = metadata
                    .initial_worker_metadata
                    .standalone_tool
                    .ok_or_else(|| anyhow::anyhow!("existing owner has no standalone tool pin"))?;
                (pin.consumer, pin.activation)
            }
            None => {
                let environment = services.environment_state_service();
                let consumer = environment
                    .get_environment_identity(environment_id)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("consumer environment not found"))?;
                let deployment = environment
                    .get_current_tool_deployment_state(environment_id)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("tool is not registered"))?;
                let (resolved_type_id, activation) = environment
                    .resolve_fresh_tool_activation(
                        &deployment,
                        &consumer,
                        &tool_name,
                        &self.auth_ctx(),
                    )
                    .await?;
                anyhow::ensure!(resolved_type_id == type_id, "tool type ID does not match");
                let ToolActivationOutcome::Ready(activation) = activation else {
                    anyhow::bail!("tool has no fresh activation: {activation:?}");
                };
                (consumer, *activation)
            }
        };
        let request = InvocationStart {
            target: Some(id_target(&owned)),
            component_id: None,
            idempotency_key: Some(IdempotencyKey::new(invocation_id.to_string()).into()),
            auth_ctx: Some(self.auth_ctx().into()),
            caller: Some(callers::account(account_id).into()),
            environment_id: Some(environment_id.into()),
            component_owner_account_id: Some(account_id.into()),
            attempt_id: Some(Uuid::new_v4().into()),
            mode: AgentInvocationMode::Await as i32,
            external_tool: Some(ExternalToolInvocation {
                tool_name: tool.into(),
                command_path: vec![command.into()],
                input: Some(input.try_into().map_err(anyhow::Error::msg)?),
                fresh_owner: true,
                admitted_activation: Some(
                    golem_common::serialization::serialize(&admitted)
                        .map_err(anyhow::Error::msg)?,
                ),
                ..Default::default()
            }),
            request_key: Some(InvocationRequestKey::external(scope, Some(key)).into()),
            ..Default::default()
        };
        Ok(StandaloneToolCall {
            owned,
            invocation_id,
            request,
        })
    }
}

/// An attached same-key session; it keeps the request side open while the test reads the
/// response side.
pub struct AttachedToolSession {
    session: InvocationSession,
}

impl StandaloneToolCall {
    pub async fn start(&self, executor: &TestWorkerExecutor) -> anyhow::Result<()> {
        let mut start = self.request.clone();
        start.mode = AgentInvocationMode::Schedule as i32;
        executor.invoke_agent_session(start).await?;
        Ok(())
    }

    pub async fn result(
        &self,
        executor: &TestWorkerExecutor,
    ) -> anyhow::Result<InvocationSessionResult> {
        let mut start = self.request.clone();
        start.mode = AgentInvocationMode::Await as i32;
        start.schedule_at = None;
        start.attempt_id = Some(Uuid::new_v4().into());
        executor.invoke_agent_session(start).await
    }

    pub async fn attach(
        &self,
        executor: &TestWorkerExecutor,
    ) -> anyhow::Result<AttachedToolSession> {
        let mut start = self.request.clone();
        start.attempt_id = Some(Uuid::new_v4().into());
        let mut session = executor.open_unvalidated_session(start).await?;
        let accepted = session.next().await?;
        assert!(
            matches!(accepted, Some(invocation_response::Response::Accepted(_))),
            "same-key acceptance: {accepted:?}"
        );
        Ok(AttachedToolSession { session })
    }
}

impl AttachedToolSession {
    pub async fn result(mut self) -> anyhow::Result<InvocationSessionResult> {
        let mut result = None;
        let mut finished = 0;
        while let Some(response) = self.session.next().await? {
            match response {
                invocation_response::Response::Result(value) => {
                    assert!(
                        result.replace(value).is_none(),
                        "one result per attached session"
                    );
                }
                invocation_response::Response::Finished(value) => {
                    assert!(
                        matches!(value.outcome, Some(Outcome::Success(_))),
                        "attached session must finish successfully"
                    );
                    finished += 1;
                }
                invocation_response::Response::Ready(_) => {}
                other => anyhow::bail!("unexpected same-key response: {other:?}"),
            }
        }
        assert_eq!(finished, 1, "one Finished per attached session");
        Ok(result.expect("same-key result"))
    }
}
