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

//! A standalone invocation of a tool by one account, and a second account that may view and
//! invoke everything in the environment but did not start the invocation.

use crate::registry::{env_path, grpc_registry, share_permissions};
use anyhow::Context;
use golem_client::api::RegistryServiceClient;
use golem_common::model::auth::TokenSecret;
use golem_common::model::component::{ComponentDto, ComponentUpdate, ToolDeploymentConfigUpdate};
use golem_common::model::environment::Environment;
use golem_common::model::tool::ToolName;
use golem_common::model::{AgentId, InvocationId, OwnedInvocationId};
use golem_common::schema::{
    ExternalTypedSchemaValue, IntoSchema, IntoTypedSchemaValue, TypedSchemaValue,
};
use golem_service_base::clients::registry::RegistryService;
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, component_update};
use reqwest::{Method, StatusCode};
use std::collections::BTreeMap;
use uuid::Uuid;

/// The tool that the provider component declares.
pub const TOOL_NAME: &str = "streaming";

/// The idempotency key of the starter's invocation.
pub const IDEMPOTENCY_KEY: &str = "standalone-tool-call";

#[derive(IntoSchema)]
struct StandaloneToolInput {
    value: String,
}

/// A completed standalone invocation of [`TOOL_NAME`] that `starter` made.
pub struct StandaloneToolCall {
    pub starter: TestUserContext<EnvBasedTestDependencies>,
    /// An account with a share that lets it view the environment and view and invoke its
    /// components, agents and tool.
    pub other: TestUserContext<EnvBasedTestDependencies>,
    env: Environment,
    caller_component: ComponentDto,
    invocation_id: OwnedInvocationId,
    owner: AgentId,
    missing_owner: AgentId,
}

impl StandaloneToolCall {
    pub fn env(&self) -> &Environment {
        &self.env
    }

    /// The component whose agent type the tool binds.
    pub fn caller_component(&self) -> &ComponentDto {
        &self.caller_component
    }

    pub fn invocation_id(&self) -> &OwnedInvocationId {
        &self.invocation_id
    }

    /// The agent ID of the invocation's owner, derived from the tool's type ID as the worker
    /// service derives it.
    pub fn owner(&self) -> AgentId {
        self.owner
    }

    /// The agent ID of an owner of the same tool that does not exist.
    pub fn missing_owner(&self) -> AgentId {
        self.missing_owner
    }

    pub async fn start(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let starter = deps.user().await?;
        let other = deps.user().await?;
        let (_, env) = starter.app_and_env().await?;
        let caller = starter
            .component(&env.id, "golem_it_tool_streaming_rust_caller_release")
            .name("standalone-tool:caller")
            .store()
            .await?;
        let provider = starter
            .component(&env.id, "golem_it_tool_streaming_rust_provider_release")
            .name("standalone-tool:provider")
            .with_tool_agent_binding(TOOL_NAME, "ToolStreamingCaller")?
            .store()
            .await?;
        starter
            .registry_service_client()
            .await
            .update_component(
                &provider.id.0,
                &ComponentUpdate {
                    tool_deployment_config_updates: Some(BTreeMap::from([(
                        TOOL_NAME.try_into().unwrap(),
                        ToolDeploymentConfigUpdate {
                            tool: None,
                            provision: None,
                            binding: Some(Default::default()),
                            initial_permissions: Some(Default::default()),
                            components: Some([caller.component_name.clone()].into()),
                            agents: None,
                        },
                    )])),
                    ..component_update(provider.revision)
                },
                None::<Vec<u8>>,
                None::<Vec<u8>>,
            )
            .await?;
        starter.deploy_environment(env.id).await?;
        let prefix = env_path(&starter, &env);
        let grantee = other.account_email.as_str();
        share_permissions(
            &starter,
            &other,
            "standalone-tool-call",
            vec![
                format!("environment({prefix}) @ {grantee} : view :"),
                format!("component({prefix}/*) @ {grantee} : view : *"),
                format!("agent({prefix}/*/*) @ {grantee} : view : *"),
                format!("agent({prefix}/*/*) @ {grantee} : invoke : *"),
                format!("tool({prefix}/{TOOL_NAME}) @ {grantee} : invoke : *"),
            ],
        )
        .await?;

        let invocation_id = invoke_no_stream(deps, &starter, &env).await?;
        let tool_name = ToolName::try_from(TOOL_NAME).map_err(anyhow::Error::msg)?;
        let type_id = grpc_registry(deps)
            .resolve_tool_type_id(env.id, &tool_name)
            .await?
            .context("the deployed tool has a type ID")?;
        let owner = AgentId::standalone_tool_invocation(env.id, type_id, invocation_id.id());
        let missing_owner =
            AgentId::standalone_tool_invocation(env.id, type_id, InvocationId(Uuid::new_v4()));
        Ok(Self {
            starter,
            other,
            env,
            caller_component: caller,
            invocation_id,
            owner,
            missing_owner,
        })
    }

    /// The status and body of the REST request `method` on `path`, relative to the runtime API
    /// of the environment, with `token`.
    pub async fn rest(
        &self,
        token: &TokenSecret,
        method: Method,
        path: &str,
    ) -> anyhow::Result<(StatusCode, String)> {
        self.send(token, method, path, None, None).await
    }

    /// The status and body of the REST request `method` on `path`, as [`Self::rest`], with
    /// `body` as its JSON body.
    pub async fn rest_with_body(
        &self,
        token: &TokenSecret,
        method: Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> anyhow::Result<(StatusCode, String)> {
        self.send(token, method, path, None, body).await
    }

    /// The status and body of the lookup of the command `no-stream` of [`TOOL_NAME`] by the
    /// idempotency key `key`, with `token`.
    pub async fn lookup(
        &self,
        token: &TokenSecret,
        key: &str,
    ) -> anyhow::Result<(StatusCode, String)> {
        let path = format!("invocations/lookup?tool={TOOL_NAME}&command=no-stream");
        self.send(token, Method::GET, &path, Some(key), None).await
    }

    async fn send(
        &self,
        token: &TokenSecret,
        method: Method,
        path: &str,
        idempotency_key: Option<&str>,
        body: Option<&serde_json::Value>,
    ) -> anyhow::Result<(StatusCode, String)> {
        let service = self.starter.deps.worker_service();
        let mut request = service
            .base_http_client()
            .await
            .request(
                method,
                format!(
                    "http://{}:{}/v1/runtime/envs/{}/{path}",
                    service.http_host(),
                    service.http_port(),
                    self.env.id
                ),
            )
            .bearer_auth(token.secret());
        if let Some(key) = idempotency_key {
            request = request.header("Idempotency-Key", key);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await?;
        Ok((response.status(), response.text().await?))
    }
}

/// The input of the command `no-stream` of [`TOOL_NAME`].
pub fn no_stream_input() -> anyhow::Result<TypedSchemaValue> {
    Ok(StandaloneToolInput {
        value: "standalone-tool-call".into(),
    }
    .into_typed_schema_value()?)
}

/// Starts the command `no-stream` of [`TOOL_NAME`] without an agent and waits for its result.
async fn invoke_no_stream(
    deps: &EnvBasedTestDependencies,
    user: &TestUserContext<EnvBasedTestDependencies>,
    env: &Environment,
) -> anyhow::Result<OwnedInvocationId> {
    let input: ExternalTypedSchemaValue =
        no_stream_input()?.try_into().map_err(anyhow::Error::msg)?;
    let service = deps.worker_service();
    let response = service
        .base_http_client()
        .await
        .post(format!(
            "http://{}:{}/v1/runtime/envs/{}/invoke-tool",
            service.http_host(),
            service.http_port(),
            env.id,
        ))
        .bearer_auth(user.token.secret())
        .header("Idempotency-Key", IDEMPOTENCY_KEY)
        .json(&serde_json::json!({
            "toolName": TOOL_NAME, "commandPath": ["no-stream"],
            "input": input, "mode": "await",
        }))
        .send()
        .await?;
    let status = response.status();
    let invocation_id = response
        .headers()
        .get("Golem-Invocation-Id")
        .and_then(|header| header.to_str().ok()?.parse::<OwnedInvocationId>().ok());
    let body = response.text().await?;
    anyhow::ensure!(
        status.is_success(),
        "standalone invocation returned {status}: {body}"
    );
    invocation_id.context("standalone invocation receipt")
}
