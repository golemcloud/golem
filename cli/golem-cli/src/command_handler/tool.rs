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

use crate::client::GolemClients;
use crate::command::tool::{
    ToolGrantCreateArgs, ToolGrantSubcommand, ToolInvokeArgs, ToolMiddlewareGrantCreateArgs,
    ToolMiddlewareGrantSubcommand, ToolMiddlewareReleaseSubcommand, ToolMiddlewareSubcommand,
    ToolReleaseSubcommand, ToolSubcommand,
};
use crate::command_handler::Handlers;
use crate::command_handler::agent::insecure_connector;
use crate::command_handler::agent::invocation_session::CliSessionRequestProvider;
use crate::command_handler::log::render_command_output_document_masked;
use crate::context::Context;
use crate::error::service::MapServiceError;
use crate::error::{PipedExitCode, ToolInvocationObservationError};
use crate::log::{
    LogColorize, Output, RawOutputReservation, end_for_closed_output, eprint_line, is_closed_pipe,
    log_action, mark_raw_output_started, print_line, print_text, set_log_output,
};
use crate::model::agent::RawAgentId;
use crate::model::environment::{
    EnvironmentResolveMode, EnvironmentToolGrantCreateView, EnvironmentToolGrantDeleteView,
    EnvironmentToolGrantGetView, EnvironmentToolGrantListView, EnvironmentToolGrantRestoreView,
    EnvironmentToolGrantView, ResolvedEnvironmentIdentity,
};
use crate::model::format::Format;
use crate::model::tool_deployment::{DeployedToolListView, DeployedToolView};
use crate::model::tool_invoke::{ToolInvocationSessionView, ToolInvokeHelpView, ToolInvokeView};
use crate::model::tool_middleware::*;
use crate::model::tool_release::{ToolReleaseListView, ToolReleaseView};
use anyhow::{anyhow, bail};
use golem_client::api::{
    AgentClient, EnvironmentClient, EnvironmentToolGrantsClient,
    EnvironmentToolMiddlewareGrantsClient, InvocationClient, ToolMiddlewareReleasesClient,
    ToolReleasesClient,
};
use golem_client::invocation_session::{
    InvocationSession, InvocationSessionStateSnapshot, ReconnectPolicy,
    drive_native_tool_session_with_stop,
};
use golem_client::model::{
    NativeToolDefinition, NativeToolDescribeRequest, NativeToolInvocationMode,
    NativeToolInvocationRequest, NativeToolInvocationResponse, NativeToolResult,
};
use golem_common::base_model::environment_tool_grant::{
    EnvironmentToolGrantCreation, EnvironmentToolGrantDeletion,
};
use golem_common::base_model::tool_release::{
    ToolReleaseByCoordinates, ToolReleaseById, ToolReleaseReference,
};
use golem_common::model::application::ApplicationName;
use golem_common::model::environment::EnvironmentName;
use golem_common::model::environment_tool_middleware_grant::{
    EnvironmentToolMiddlewareGrantCreation, EnvironmentToolMiddlewareGrantDeletion,
};
use golem_common::model::invocation_session_public::{
    INVOCATION_SESSION_VERSION, PublicClientMessage, PublicInvocationResult,
    PublicNativeToolTarget, PublicTypedValue,
};
use golem_common::model::tool_middleware_release::{
    ToolMiddlewareReleaseByCoordinates, ToolMiddlewareReleaseById, ToolMiddlewareReleaseReference,
};
use golem_common::model::{AgentId, IdempotencyKey};
use golem_common::schema::{ExternalTypedSchemaValue, SchemaGraph, SchemaType, SchemaValue};
use golem_schema::tool::process::{self, ParsedProcessCommand};
use jiff::Timestamp;
use std::io::Read;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};

pub struct ToolCommandHandler {
    ctx: Arc<Context>,
}

/// The consumer environment and optional hosting agent of a tool call.
#[derive(Clone)]
pub(crate) struct ToolOwner {
    pub application_name: ApplicationName,
    pub environment_name: EnvironmentName,
    pub agent_id: Option<AgentId>,
    /// The environment the owner lives in.
    pub environment: ResolvedEnvironmentIdentity,
}

impl ToolCommandHandler {
    pub fn new(ctx: Arc<Context>) -> Self {
        Self { ctx }
    }

    pub async fn handle_command(
        &self,
        subcommand: ToolSubcommand,
        raw_output_guard: Option<&mut RawOutputReservation>,
    ) -> anyhow::Result<()> {
        match subcommand {
            ToolSubcommand::List => self.cmd_list().await,
            ToolSubcommand::Get { tool_name } => self.cmd_get(tool_name).await,
            ToolSubcommand::Invoke(args) => self.cmd_invoke(args, raw_output_guard).await,
            ToolSubcommand::Release { subcommand } => self.handle_release(subcommand).await,
            ToolSubcommand::Grant { subcommand } => self.handle_grant(subcommand).await,
            ToolSubcommand::Middleware { subcommand } => self.handle_middleware(subcommand).await,
        }
    }

    async fn handle_middleware(&self, command: ToolMiddlewareSubcommand) -> anyhow::Result<()> {
        match command {
            ToolMiddlewareSubcommand::List => {
                let environment = self
                    .ctx
                    .environment_handler()
                    .resolve_environment(EnvironmentResolveMode::Any)
                    .await?;
                let middlewares = environment
                    .with_current_deployment_revision_or_default_warn(|revision| async move {
                        Ok(self
                            .ctx
                            .golem_clients()
                            .await?
                            .environment
                            .list_deployment_registered_tool_middlewares(
                                &environment.environment_id.0,
                                revision.into(),
                            )
                            .await
                            .map_service_error()?
                            .values)
                    })
                    .await?;
                self.ctx
                    .log_handler()
                    .log_output(DeployedToolMiddlewareListView { middlewares })?;
            }
            ToolMiddlewareSubcommand::Get { middleware_name } => {
                let environment = self
                    .ctx
                    .environment_handler()
                    .resolve_environment(EnvironmentResolveMode::Any)
                    .await?;
                let revision = environment.current_deployment_or_err()?.deployment_revision;
                let middleware = self
                    .ctx
                    .golem_clients()
                    .await?
                    .environment
                    .get_deployment_registered_tool_middleware(
                        &environment.environment_id.0,
                        revision.into(),
                        middleware_name.as_str(),
                    )
                    .await
                    .map_service_error()?;
                self.ctx
                    .log_handler()
                    .log_output(DeployedToolMiddlewareView { middleware })?;
            }
            ToolMiddlewareSubcommand::Release { subcommand } => {
                self.handle_middleware_release(subcommand).await?
            }
            ToolMiddlewareSubcommand::Grant { subcommand } => {
                self.handle_middleware_grant(subcommand).await?
            }
        }
        Ok(())
    }

    async fn handle_middleware_release(
        &self,
        command: ToolMiddlewareReleaseSubcommand,
    ) -> anyhow::Result<()> {
        let clients = self.ctx.golem_clients().await?;
        let output = match command {
            ToolMiddlewareReleaseSubcommand::List { account_id } => {
                let account_id = account_id.unwrap_or(*clients.account_id());
                let releases = clients
                    .tool_middleware_releases
                    .list_account_tool_middleware_releases(&account_id.0)
                    .await
                    .map_service_error()?
                    .values;
                return self
                    .ctx
                    .log_handler()
                    .log_output(ToolMiddlewareReleaseListView { releases });
            }
            ToolMiddlewareReleaseSubcommand::Get { release_id } => clients
                .tool_middleware_releases
                .get_tool_middleware_release(&release_id.0)
                .await
                .map_service_error()?,
            ToolMiddlewareReleaseSubcommand::DePublish { release_id } => clients
                .tool_middleware_releases
                .de_publish_tool_middleware_release(&release_id.0)
                .await
                .map_service_error()?,
            ToolMiddlewareReleaseSubcommand::Restore { release_id } => clients
                .tool_middleware_releases
                .restore_tool_middleware_release(&release_id.0)
                .await
                .map_service_error()?,
        };
        self.ctx
            .log_handler()
            .log_output(ToolMiddlewareReleaseView { release: output })?;
        Ok(())
    }

    async fn handle_middleware_grant(
        &self,
        command: ToolMiddlewareGrantSubcommand,
    ) -> anyhow::Result<()> {
        match command {
            ToolMiddlewareGrantSubcommand::Create(args) => {
                self.cmd_middleware_grant_create(args).await?
            }
            ToolMiddlewareGrantSubcommand::List => {
                let environment = self
                    .ctx
                    .environment_handler()
                    .resolve_environment(EnvironmentResolveMode::Any)
                    .await?;
                let grants = self
                    .ctx
                    .golem_clients()
                    .await?
                    .environment_tool_middleware_grants
                    .list_environment_tool_middleware_grants(&environment.environment_id.0)
                    .await
                    .map_service_error()?
                    .values
                    .into_iter()
                    .map(Into::into)
                    .collect();
                self.ctx
                    .log_handler()
                    .log_output(EnvironmentToolMiddlewareGrantListView { grants })?;
            }
            ToolMiddlewareGrantSubcommand::Get { grant_id } => {
                let grant = self
                    .ctx
                    .golem_clients()
                    .await?
                    .environment_tool_middleware_grants
                    .get_environment_tool_middleware_grant(&grant_id.0)
                    .await
                    .map_service_error()?;
                self.ctx
                    .log_handler()
                    .log_output(EnvironmentToolMiddlewareGrantGetView {
                        grant: grant.into(),
                    })?;
            }
            ToolMiddlewareGrantSubcommand::Delete { grant_id } => {
                self.ctx
                    .golem_clients()
                    .await?
                    .environment_tool_middleware_grants
                    .delete_environment_tool_middleware_grant(
                        &grant_id.0,
                        &EnvironmentToolMiddlewareGrantDeletion { automatic: false },
                    )
                    .await
                    .map_service_error()?;
                self.ctx
                    .log_handler()
                    .log_output(EnvironmentToolMiddlewareGrantDeleteView { grant_id })?;
            }
            ToolMiddlewareGrantSubcommand::Restore { grant_id } => {
                let grant = self
                    .ctx
                    .golem_clients()
                    .await?
                    .environment_tool_middleware_grants
                    .restore_environment_tool_middleware_grant(&grant_id.0)
                    .await
                    .map_service_error()?;
                self.ctx
                    .log_handler()
                    .log_output(EnvironmentToolMiddlewareGrantRestoreView {
                        grant: grant.into(),
                    })?;
            }
        }
        Ok(())
    }

    async fn cmd_middleware_grant_create(
        &self,
        args: ToolMiddlewareGrantCreateArgs,
    ) -> anyhow::Result<()> {
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;
        let release = match (args.release_id, args.account, args.name, args.version) {
            (Some(release_id), None, None, None) => {
                ToolMiddlewareReleaseReference::ById(ToolMiddlewareReleaseById { release_id })
            }
            (None, Some(account), Some(name), Some(version)) => {
                ToolMiddlewareReleaseReference::ByCoordinates(ToolMiddlewareReleaseByCoordinates {
                    account,
                    name,
                    version,
                })
            }
            _ => unreachable!("clap validates the tool middleware release reference"),
        };
        let grant = self
            .ctx
            .golem_clients()
            .await?
            .environment_tool_middleware_grants
            .create_environment_tool_middleware_grant(
                &environment.environment_id.0,
                &EnvironmentToolMiddlewareGrantCreation {
                    release,
                    automatic: false,
                },
            )
            .await
            .map_service_error()?;
        self.ctx
            .log_handler()
            .log_output(EnvironmentToolMiddlewareGrantCreateView {
                grant: grant.into(),
            })?;
        Ok(())
    }

    async fn cmd_invoke(
        &self,
        args: ToolInvokeArgs,
        raw_output_guard: Option<&mut RawOutputReservation>,
    ) -> anyhow::Result<()> {
        self.ctx.silence_app_context_init().await;
        let (tool_name, tool_args) = args
            .tool_args
            .split_first()
            .expect("clap requires a tool name");
        let tool_name = golem_common::model::tool::ToolName::try_from(tool_name.as_str())
            .map_err(anyhow::Error::msg)?;
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;
        let owner = if let Some(raw) = args.agent {
            self.resolve_tool_owner(raw).await?
        } else {
            ToolOwner {
                application_name: environment.application_name.clone(),
                environment_name: environment.environment_name.clone(),
                agent_id: None,
                environment,
            }
        };
        let (command_path, input, stdin, stdout, stderr, result_is_status) = {
            let definition = self.describe_bound_tool(&owner, tool_name.as_str()).await?;
            match process::parse_command(&definition.definition, tool_args, &Default::default())
                .map_err(anyhow::Error::msg)?
            {
                ParsedProcessCommand::Help(help) => {
                    return if self.ctx.format() == Format::Text {
                        print_text(help);
                        Ok(())
                    } else {
                        self.ctx
                            .log_handler()
                            .log_output(ToolInvokeHelpView { help })
                    };
                }
                ParsedProcessCommand::Invoke {
                    command_path,
                    input,
                    stdin,
                    stdout,
                    stderr,
                    result_is_status,
                    ..
                } => (
                    command_path,
                    Some(ExternalTypedSchemaValue::try_from(*input).map_err(anyhow::Error::msg)?),
                    stdin,
                    stdout,
                    stderr,
                    result_is_status,
                ),
            }
        };
        // A management call uses process stdio for MCP, not for tool streams.
        // Required channels remain subject to the native attachment validator.
        let (stdin, stdout, stderr) = if self.ctx.pinned_environment().is_some() {
            (false, false, false)
        } else {
            (stdin, stdout, stderr)
        };
        if let Some(guard) = raw_output_guard {
            set_log_output(Output::BufferedUntilErr);
            let streaming = !args.trigger && args.schedule_at.is_none();
            guard.narrow_to(streaming && stdout, streaming && stderr);
        }
        let report_destination = live_report_destination(stdout, stderr);
        let key = match args.idempotency_key {
            Some(key) if key.value != "-" => key,
            _ => IdempotencyKey::fresh(),
        };
        log_action(
            "Using",
            format!("idempotency key: {}", key.value.log_color_highlight()),
        );
        if !args.trigger && args.schedule_at.is_none() && self.ctx.pinned_environment().is_none() {
            let public_target = public_target(&owner);
            let input = public_typed_value(input)?;
            let initial = InvocationSessionStateSnapshot {
                delivered_output_cursors: Default::default(),
                stable_stream_bindings: Default::default(),
                accepted_invocation: None,
                pending_operation: Some(PublicClientMessage::ToolStart {
                    attempt_id: uuid::Uuid::new_v4(),
                    application: owner.application_name.to_string(),
                    environment: owner.environment_name.to_string(),
                    idempotency_key: key.value.clone(),
                    tool_name: tool_name.to_string(),
                    command_path: command_path.clone(),
                    target: public_target.clone(),
                    input: Box::new(input),
                    stdin,
                    stdout,
                    stderr,
                    env_overlay: Default::default(),
                    version: INVOCATION_SESSION_VERSION,
                }),
                session_token: None,
            };
            let mut reader = stdin.then(process_stdin_reader).transpose()?;
            let mut writer = EndsOnClosedPipe(tokio::io::stdout());
            let mut stderr_writer = EndsOnClosedPipe(tokio::io::stderr());
            let connector = if self.ctx.allow_insecure() {
                Some(insecure_connector()?)
            } else {
                None
            };
            let session = InvocationSession::open(
                Arc::new(CliSessionRequestProvider::new(
                    self.ctx.clone(),
                    owner.environment.environment_id,
                )),
                connector,
                ReconnectPolicy::Unlimited,
                initial,
                false,
                Arc::new(()),
            )
            .await
            .map_err(anyhow::Error::msg)?;
            let cancelled = async {
                let _ = tokio::signal::ctrl_c().await;
            };
            let bindings = session.delivery_tracker();
            let result = match drive_native_tool_session_with_stop(
                session,
                reader.take(),
                &mut writer,
                &mut stderr_writer,
                cancelled,
                std::future::pending::<()>(),
                |_| {},
            )
            .await
            {
                Ok(result) => result,
                Err(error) => {
                    use golem_client::invocation_session::SessionTransportError;
                    if matches!(&error, SessionTransportError::Io(io_error)
                        if io_error.kind() == std::io::ErrorKind::Interrupted)
                    {
                        return finish_tool_report(130);
                    }
                    if matches!(&error, SessionTransportError::CompletionFailure { .. })
                        && let Some(accepted) = bindings.snapshot().accepted_invocation
                    {
                        let invocation_id = accepted.to_string();
                        if let Ok(clients) = self.ctx.golem_clients().await
                            && let Ok(Ok(invocation)) = tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                clients.invocation.get_invocation(
                                    &owner.environment.environment_id.0,
                                    &invocation_id,
                                    None,
                                ),
                            )
                            .await
                            && invocation.summary.state
                                == golem_client::model::InvocationState::Cancelled
                        {
                            return finish_tool_report(130);
                        }
                    }
                    return Err(anyhow!(error));
                }
            };
            let accepted = bindings
                .snapshot()
                .accepted_invocation
                .ok_or_else(|| anyhow!("the tool session ended without an acceptance"))?;
            let view = ToolInvocationSessionView {
                target: accepted.agent_id().map_or(public_target, |agent_id| {
                    PublicNativeToolTarget::Agent {
                        agent_id: *agent_id,
                    }
                }),
                idempotency_key: accepted.id(),
                invocation_id: accepted.to_string(),
                result,
            };
            let exit_code = public_tool_exit_code(&view.result, result_is_status)?;
            if report_destination == LiveReportDestination::Suppress {
                return finish_tool_report(exit_code);
            }
            let rendered = if self.ctx.format() == Format::Text {
                crate::model::tool_invoke::session_result_text(&view.result)?
            } else {
                render_command_output_document_masked(
                    self.ctx.format(),
                    self.ctx.should_colorize(),
                    self.ctx.masking_config(),
                    view,
                )?
            };
            if !rendered.is_empty() {
                if report_destination == LiveReportDestination::Stderr {
                    eprint_line(rendered);
                } else {
                    print_line(rendered);
                }
            }
            return finish_tool_report(exit_code);
        }
        let mode = if args.trigger || args.schedule_at.is_some() {
            NativeToolInvocationMode::Schedule
        } else {
            NativeToolInvocationMode::Await
        };
        let input = Some(
            tool_input_or_empty(input)
                .try_into()
                .map_err(anyhow::Error::msg)?,
        );
        let response = Self::invoke_tool_scalar(
            self.ctx.golem_clients().await?,
            &owner,
            tool_name.as_str(),
            command_path,
            input,
            &key,
            mode,
            args.schedule_at,
        )
        .await?;
        let exit_code = match &response.result {
            Some(NativeToolResult::Failure(failure)) => {
                if matches!(
                    failure.error,
                    golem_common::model::tool::SerializableToolRpcError::Cancelled
                ) {
                    130
                } else {
                    1
                }
            }
            Some(NativeToolResult::Success(success)) if result_is_status => {
                let value = success
                    .result
                    .clone()
                    .map(ExternalTypedSchemaValue::into_inner);
                process::render_result(true, true, value.as_ref())
                    .map_err(anyhow::Error::msg)?
                    .exit_code
            }
            _ => 0,
        };
        if self.ctx.format() == Format::Text {
            print_line(&response.invocation_id);
        } else {
            print_line(render_command_output_document_masked(
                self.ctx.format(),
                self.ctx.should_colorize(),
                self.ctx.masking_config(),
                ToolInvokeView { response },
            )?);
        }
        finish_tool_report(exit_code)
    }

    /// Resolves an existing agent as a tool owner, the same way for every native tool client.
    /// It never creates the agent and never falls back to a component target.
    pub(crate) async fn resolve_tool_owner(&self, agent: RawAgentId) -> anyhow::Result<ToolOwner> {
        let agent_handler = self.ctx.agent_handler();
        let matched = agent_handler.match_agent_id(agent).await?;
        let (_, agent_id) = agent_handler.component_by_agent_id_match(&matched).await?;
        let environment = matched.environment;
        Ok(ToolOwner {
            application_name: environment.application_name.clone(),
            environment_name: environment.environment_name.clone(),
            agent_id: Some(agent_id),
            environment,
        })
    }

    /// Returns the effective definition of a tool bound to the owner, as middleware presents it.
    pub(crate) async fn describe_bound_tool(
        &self,
        owner: &ToolOwner,
        tool_name: &str,
    ) -> anyhow::Result<NativeToolDefinition> {
        Ok(self
            .ctx
            .golem_clients()
            .await?
            .agent
            .describe_tool(
                &owner.environment.environment_id.0,
                &NativeToolDescribeRequest {
                    agent_id: owner.agent_id.map(|id| id.0),
                    tool_name: tool_name.to_string(),
                },
            )
            .await
            .map_service_error()?)
    }

    /// The declaration names of the tools registered in the owner's environment, from its current
    /// deployment. A declaration can name a tool whose root command has another name; the owner's
    /// own code reaches the tool by the declaration name. Which of them are bound to the owner is
    /// a separate question; see [`Self::describe_bound_tool`].
    pub(crate) async fn registered_tool_names(
        &self,
        owner: &ToolOwner,
    ) -> anyhow::Result<Vec<String>> {
        let environment = &owner.environment;
        environment
            .with_current_deployment_revision_or_default_warn(|revision| async move {
                Ok(self
                    .ctx
                    .golem_clients()
                    .await?
                    .environment
                    .list_deployment_registered_tools(
                        &environment.environment_id.0,
                        revision.into(),
                    )
                    .await
                    .map_service_error()?
                    .values
                    .into_iter()
                    .map(|tool| tool.name.to_string())
                    .collect())
            })
            .await
    }

    /// Submits one scalar tool invocation under the given idempotency key.
    #[allow(clippy::too_many_arguments)]
    async fn invoke_tool_scalar(
        clients: &GolemClients,
        owner: &ToolOwner,
        tool_name: &str,
        command_path: Vec<String>,
        input: Option<ExternalTypedSchemaValue>,
        key: &IdempotencyKey,
        mode: NativeToolInvocationMode,
        schedule_at: Option<Timestamp>,
    ) -> anyhow::Result<NativeToolInvocationResponse> {
        let awaited = matches!(mode, NativeToolInvocationMode::Await);
        let mut response = clients
            .agent
            .invoke_tool(
                &owner.environment.environment_id.0,
                tool_name,
                Some(&key.value),
                &NativeToolInvocationRequest {
                    agent_id: owner.agent_id.map(|id| id.0),
                    command_path,
                    input,
                    mode,
                    schedule_at,
                    env_overlay: Default::default(),
                },
            )
            .await
            .map_service_error()?;
        let observed: anyhow::Result<()> = async {
            while awaited && response.result.is_none() {
                let invocation = clients
                    .invocation
                    .get_invocation(
                        &owner.environment.environment_id.0,
                        &response.invocation_id,
                        None,
                    )
                    .await
                    .map_service_error()?;
                match polled_tool_result(&invocation.summary.state, invocation.result)? {
                    Some(result) => {
                        response.status = Some(
                            if invocation.summary.state
                                == golem_client::model::InvocationState::Cancelled
                            {
                                golem_client::model::InvocationStatus::Cancelled
                            } else {
                                golem_client::model::InvocationStatus::Complete
                            },
                        );
                        response.result = Some(result);
                    }
                    None => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
                }
            }
            Ok(())
        }
        .await;
        if let Err(source) = observed {
            return Err(ToolInvocationObservationError {
                response,
                environment_id: owner.environment.environment_id,
                request_idempotency_key: key.value.clone(),
                source,
            }
            .into());
        }
        Ok(response)
    }

    async fn cmd_list(&self) -> anyhow::Result<()> {
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;
        let tools = environment
            .with_current_deployment_revision_or_default_warn(|revision| async move {
                Ok(self
                    .ctx
                    .golem_clients()
                    .await?
                    .environment
                    .list_deployment_registered_tools(
                        &environment.environment_id.0,
                        revision.into(),
                    )
                    .await
                    .map_service_error()?
                    .values)
            })
            .await?;
        self.ctx
            .log_handler()
            .log_output(DeployedToolListView { tools })?;
        Ok(())
    }

    async fn cmd_get(
        &self,
        tool_name: golem_common::base_model::tool::ToolName,
    ) -> anyhow::Result<()> {
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;
        let revision = environment.current_deployment_or_err()?.deployment_revision;
        let tool = self
            .ctx
            .golem_clients()
            .await?
            .environment
            .get_deployment_registered_tool(
                &environment.environment_id.0,
                revision.into(),
                tool_name.as_str(),
            )
            .await
            .map_service_error()?;
        self.ctx
            .log_handler()
            .log_output(DeployedToolView { tool })?;
        Ok(())
    }

    async fn handle_release(&self, subcommand: ToolReleaseSubcommand) -> anyhow::Result<()> {
        let clients = self.ctx.golem_clients().await?;
        match subcommand {
            ToolReleaseSubcommand::List { account_id } => {
                let account_id = account_id.unwrap_or(*clients.account_id());
                let releases = clients
                    .tool_releases
                    .list_account_tool_releases(&account_id.0)
                    .await
                    .map_service_error()?
                    .values;
                self.ctx
                    .log_handler()
                    .log_output(ToolReleaseListView { releases })?;
            }
            ToolReleaseSubcommand::Get { release_id } => {
                let release = clients
                    .tool_releases
                    .get_tool_release(&release_id.0)
                    .await
                    .map_service_error()?;
                self.ctx
                    .log_handler()
                    .log_output(ToolReleaseView { release })?;
            }
            ToolReleaseSubcommand::DePublish { release_id } => {
                let release = clients
                    .tool_releases
                    .de_publish_tool_release(&release_id.0)
                    .await
                    .map_service_error()?;
                self.ctx
                    .log_handler()
                    .log_output(ToolReleaseView { release })?;
            }
            ToolReleaseSubcommand::Restore { release_id } => {
                let release = clients
                    .tool_releases
                    .restore_tool_release(&release_id.0)
                    .await
                    .map_service_error()?;
                self.ctx
                    .log_handler()
                    .log_output(ToolReleaseView { release })?;
            }
        }
        Ok(())
    }

    async fn handle_grant(&self, subcommand: ToolGrantSubcommand) -> anyhow::Result<()> {
        match subcommand {
            ToolGrantSubcommand::Create(args) => self.cmd_grant_create(args).await,
            ToolGrantSubcommand::List => {
                let environment = self
                    .ctx
                    .environment_handler()
                    .resolve_environment(EnvironmentResolveMode::Any)
                    .await?;
                let grants = self
                    .ctx
                    .golem_clients()
                    .await?
                    .environment_tool_grants
                    .list_environment_tool_grants(&environment.environment_id.0)
                    .await
                    .map_service_error()?
                    .values
                    .into_iter()
                    .map(Into::into)
                    .collect();
                self.ctx
                    .log_handler()
                    .log_output(EnvironmentToolGrantListView { grants })?;
                Ok(())
            }
            ToolGrantSubcommand::Get { grant_id } => {
                let grant = self
                    .ctx
                    .golem_clients()
                    .await?
                    .environment_tool_grants
                    .get_environment_tool_grant(&grant_id.0)
                    .await
                    .map_service_error()?;
                self.ctx
                    .log_handler()
                    .log_output(EnvironmentToolGrantGetView {
                        grant: grant.into(),
                    })?;
                Ok(())
            }
            ToolGrantSubcommand::Delete { grant_id } => {
                self.ctx
                    .golem_clients()
                    .await?
                    .environment_tool_grants
                    .delete_environment_tool_grant(
                        &grant_id.0,
                        &EnvironmentToolGrantDeletion { automatic: false },
                    )
                    .await
                    .map_service_error()?;
                self.ctx
                    .log_handler()
                    .log_output(EnvironmentToolGrantDeleteView { grant_id })?;
                Ok(())
            }
            ToolGrantSubcommand::Restore { grant_id } => {
                let grant = self
                    .ctx
                    .golem_clients()
                    .await?
                    .environment_tool_grants
                    .restore_environment_tool_grant(&grant_id.0)
                    .await
                    .map_service_error()?;
                self.ctx
                    .log_handler()
                    .log_output(EnvironmentToolGrantRestoreView {
                        grant: grant.into(),
                    })?;
                Ok(())
            }
        }
    }

    async fn cmd_grant_create(&self, args: ToolGrantCreateArgs) -> anyhow::Result<()> {
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;
        let release = match (args.release_id, args.account, args.name, args.version) {
            (Some(release_id), None, None, None) => {
                ToolReleaseReference::ById(ToolReleaseById { release_id })
            }
            (None, Some(account), Some(name), Some(version)) => {
                ToolReleaseReference::ByCoordinates(ToolReleaseByCoordinates {
                    account,
                    name,
                    version,
                })
            }
            _ => unreachable!("clap validates the tool release reference"),
        };
        let grant = self
            .ctx
            .golem_clients()
            .await?
            .environment_tool_grants
            .create_environment_tool_grant(
                &environment.environment_id.0,
                &EnvironmentToolGrantCreation {
                    release,
                    automatic: false,
                },
            )
            .await
            .map_service_error()?;
        self.ctx
            .log_handler()
            .log_output(EnvironmentToolGrantCreateView {
                grant: EnvironmentToolGrantView::from(grant),
            })?;
        Ok(())
    }
}

fn tool_input_or_empty(
    input: Option<ExternalTypedSchemaValue>,
) -> golem_common::schema::TypedSchemaValue {
    input
        .map(ExternalTypedSchemaValue::into_inner)
        .unwrap_or_else(|| {
            golem_common::schema::TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::record(vec![])),
                SchemaValue::Record { fields: vec![] },
            )
        })
}

/// The owner as a live session names the target of a tool call.
pub(crate) fn public_target(owner: &ToolOwner) -> PublicNativeToolTarget {
    match &owner.agent_id {
        Some(agent_id) => PublicNativeToolTarget::Agent {
            agent_id: *agent_id,
        },
        None => PublicNativeToolTarget::Standalone {},
    }
}

pub(crate) fn public_typed_value(
    input: Option<ExternalTypedSchemaValue>,
) -> anyhow::Result<PublicTypedValue> {
    let (schema, value) = tool_input_or_empty(input).into_parts();
    let value = golem_common::schema::public_json::encode_public_schema_value(
        &schema,
        &schema.root,
        &value,
        |_, _| {
            Err(golem_common::schema::public_json::PublicSchemaValueError::new(
            golem_common::model::invocation_session_public::PublicErrorCode::UnsupportedValue,
            "typed tool input cannot contain streams; process streams are bound from the command declaration",
        ))
        },
    )?;
    Ok(PublicTypedValue {
        graph: schema,
        value,
    })
}

fn process_stdin_reader() -> anyhow::Result<Pin<Box<dyn AsyncRead + Send>>> {
    let stdin = crate::command_handler::interactive::stdin("the tool's stdin")?;
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    std::thread::spawn(move || {
        let mut stdin = stdin.lock();
        let mut buffer = [0; 64 * 1024];
        loop {
            let item = match stdin.read(&mut buffer) {
                Ok(0) => return,
                Ok(count) => Ok(bytes::Bytes::copy_from_slice(&buffer[..count])),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => Err(error),
            };
            let failed = item.is_err();
            if sender.blocking_send(item).is_err() || failed {
                return;
            }
        }
    });
    Ok(Box::pin(tokio_util::io::StreamReader::new(
        tokio_stream::wrappers::ReceiverStream::new(receiver),
    )))
}

/// A standard stream of the process that ends the process when the reader has gone.
struct EndsOnClosedPipe<W>(W);

impl<W: AsyncWrite + Unpin> AsyncWrite for EndsOnClosedPipe<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let polled = Pin::new(&mut self.0).poll_write(cx, buf);
        if let std::task::Poll::Ready(Ok(written)) = &polled
            && *written != 0
        {
            mark_raw_output_started();
        }
        end_if_closed_pipe(&polled);
        polled
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let polled = Pin::new(&mut self.0).poll_flush(cx);
        end_if_closed_pipe(&polled);
        polled
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let polled = Pin::new(&mut self.0).poll_shutdown(cx);
        end_if_closed_pipe(&polled);
        polled
    }
}

fn end_if_closed_pipe<T>(polled: &std::task::Poll<std::io::Result<T>>) {
    if let std::task::Poll::Ready(Err(error)) = polled
        && is_closed_pipe(error)
    {
        end_for_closed_output();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LiveReportDestination {
    Stdout,
    Stderr,
    Suppress,
}

fn live_report_destination(raw_stdout: bool, raw_stderr: bool) -> LiveReportDestination {
    match (raw_stdout, raw_stderr) {
        (false, _) => LiveReportDestination::Stdout,
        (true, false) => LiveReportDestination::Stderr,
        (true, true) => LiveReportDestination::Suppress,
    }
}

fn public_tool_exit_code(
    result: &PublicInvocationResult,
    result_is_status: bool,
) -> anyhow::Result<u8> {
    match result {
        PublicInvocationResult::ToolFailure { code, .. } => {
            Ok(if code == "cancelled" { 130 } else { 1 })
        }
        PublicInvocationResult::ToolSuccess { result } if result_is_status => {
            let typed = result
                .as_ref()
                .map(|result| {
                    let value = golem_common::schema::public_json::decode_public_schema_value(
                        &result.graph,
                        &result.graph.root,
                        &result.value,
                        golem_common::schema::public_json::PublicStreamReferencePolicy::None,
                        |_, _| unreachable!("process status has no streams"),
                    )
                    .map_err(anyhow::Error::msg)?;
                    Ok::<_, anyhow::Error>(golem_common::schema::TypedSchemaValue::new(
                        result.graph.clone(),
                        value,
                    ))
                })
                .transpose()?;
            Ok(process::render_result(true, true, typed.as_ref())
                .map_err(anyhow::Error::msg)?
                .exit_code)
        }
        PublicInvocationResult::ToolSuccess { .. } => Ok(0),
        _ => bail!("tool invocation returned a non-tool result"),
    }
}

fn finish_tool_report(exit_code: u8) -> anyhow::Result<()> {
    if exit_code != 0 {
        Err(anyhow!(PipedExitCode(exit_code)))
    } else {
        Ok(())
    }
}

fn polled_tool_result(
    state: &golem_client::model::InvocationState,
    outcome: Option<golem_client::model::InvocationOutcome>,
) -> anyhow::Result<Option<NativeToolResult>> {
    use golem_client::model::{InvocationOutcome, InvocationState, NativeToolFailure};
    if *state == InvocationState::Cancelled {
        return Ok(Some(NativeToolResult::Failure(NativeToolFailure {
            error: golem_common::model::tool::SerializableToolRpcError::Cancelled,
        })));
    }
    if !crate::command_handler::invocation::is_terminal(state) {
        return Ok(None);
    }
    match outcome {
        Some(InvocationOutcome::Tool(result)) => Ok(Some(result.result)),
        Some(InvocationOutcome::Failure(failure)) => bail!(failure.error),
        Some(InvocationOutcome::BackgroundFailure(failure)) => bail!(failure.error),
        Some(_) => bail!("invocation returned a non-tool outcome"),
        None => bail!("tool invocation ended in state {state} without a result"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LiveReportDestination, finish_tool_report, live_report_destination, public_tool_exit_code,
        public_typed_value,
    };
    use crate::error::PipedExitCode;
    use crate::log::{
        Output, RawOutputDiagnostics, RawOutputReservation, TracingSuppression, TracingWriter,
        mark_raw_output_started, reservation_aware_output, tracing_writer,
    };
    use golem_common::model::invocation_session_public::PublicInvocationResult;
    use golem_common::schema::{
        NamedFieldType, SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue,
    };
    use test_r::test;

    #[test]
    fn native_session_input_uses_public_schema_json_not_internal_value_encoding() {
        let graph = SchemaGraph::anonymous(SchemaType::record(vec![
            NamedFieldType {
                name: "mode".to_string(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
            NamedFieldType {
                name: "count".to_string(),
                body: SchemaType::u64(),
                metadata: Default::default(),
            },
        ]));
        let value = TypedSchemaValue::new(
            graph.clone(),
            SchemaValue::Record {
                fields: vec![
                    SchemaValue::String("marker-echo".to_string()),
                    SchemaValue::U64(u64::MAX),
                ],
            },
        );
        let public = public_typed_value(Some(value.try_into().unwrap())).unwrap();
        assert_eq!(public.graph, graph);
        assert_eq!(
            public.value,
            serde_json::json!({
                "kind": "record",
                "value": {"fields": [
                    {"kind": "string", "value": "marker-echo"},
                    {"kind": "u64", "value": "18446744073709551615"}
                ]}
            })
        );
        assert_eq!(
            public_typed_value(None).unwrap().value,
            serde_json::json!({"kind": "record", "value": {"fields": []}})
        );
    }

    #[test]
    fn raw_process_stdout_keeps_structured_report_on_stderr() {
        assert_eq!(
            live_report_destination(true, false),
            LiveReportDestination::Stderr
        );
        assert_eq!(
            live_report_destination(false, true),
            LiveReportDestination::Stdout
        );
        assert_eq!(
            live_report_destination(true, true),
            LiveReportDestination::Suppress
        );
        {
            let _reservation = RawOutputReservation::new(false, true);
            assert_eq!(reservation_aware_output(Output::Stderr), Output::Stdout);
        }
        {
            let _reservation = RawOutputReservation::new(true, false);
            assert_eq!(reservation_aware_output(Output::Stdout), Output::Stderr);
        }
        {
            let mut reservation = RawOutputReservation::new(true, true);
            assert_eq!(
                reservation_aware_output(Output::Stdout),
                Output::BufferedUntilErr
            );
            assert_eq!(
                reservation_aware_output(Output::Stderr),
                Output::BufferedUntilErr
            );
            {
                let _diagnostics = RawOutputDiagnostics::new();
                assert_eq!(reservation_aware_output(Output::Stderr), Output::Stderr);
            }
            mark_raw_output_started();
            {
                let _diagnostics = RawOutputDiagnostics::new();
                assert_eq!(reservation_aware_output(Output::Stderr), Output::None);
            }
            reservation.narrow_to(true, false);
            {
                let _diagnostics = RawOutputDiagnostics::new();
                assert_eq!(reservation_aware_output(Output::Stderr), Output::Stderr);
            }
        }
    }

    #[test]
    fn observed_structured_tool_failure_uses_failure_exit_status() {
        let public_success = PublicInvocationResult::ToolSuccess { result: None };
        let payload = TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::record(vec![NamedFieldType {
                name: "field".into(),
                body: SchemaType::string(),
                metadata: Default::default(),
            }])),
            SchemaValue::Record {
                fields: vec![SchemaValue::String("postal_code".into())],
            },
        );
        let public_failure = PublicInvocationResult::ToolFailure {
            code: "custom-error".to_string(),
            message: Some("MissingField".to_string()),
            custom_error: Some(public_typed_value(Some(payload.try_into().unwrap())).unwrap()),
        };
        let text = crate::model::tool_invoke::session_result_text(&public_failure).unwrap();
        let (message, payload) = text.split_once('\n').expect("typed error payload");
        assert_eq!(message, "custom-error: MissingField");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(payload).unwrap(),
            serde_json::json!({"field": "postal_code"})
        );
        assert_eq!(public_tool_exit_code(&public_success, false).unwrap(), 0);
        assert_eq!(public_tool_exit_code(&public_failure, false).unwrap(), 1);
        let cancelled = PublicInvocationResult::ToolFailure {
            code: "cancelled".into(),
            message: None,
            custom_error: None,
        };
        assert_eq!(public_tool_exit_code(&cancelled, false).unwrap(), 130);
        assert!(finish_tool_report(0).is_ok());
        let error = finish_tool_report(1).unwrap_err();
        assert_eq!(
            error.downcast_ref::<PipedExitCode>().map(|exit| exit.0),
            Some(1)
        );

        for (raw_stdout, raw_stderr) in [(true, false), (false, true), (true, true)] {
            let _destination = live_report_destination(raw_stdout, raw_stderr);
            assert_eq!(
                finish_tool_report(public_tool_exit_code(&public_failure, false).unwrap())
                    .unwrap_err()
                    .downcast_ref::<PipedExitCode>()
                    .map(|exit| exit.0),
                Some(1)
            );
        }
    }

    #[test]
    fn only_a_declared_process_status_controls_the_exit_code() {
        use golem_common::schema::IntoTypedSchemaValue;
        for code in [0, 7, 130, 255] {
            let typed = golem_schema::tool::ProcessExitStatus { exit_code: code }
                .into_typed_schema_value()
                .unwrap();
            let result = PublicInvocationResult::ToolSuccess {
                result: Some(public_typed_value(Some(typed.try_into().unwrap())).unwrap()),
            };
            assert_eq!(public_tool_exit_code(&result, true).unwrap(), code);
            assert_eq!(public_tool_exit_code(&result, false).unwrap(), 0);
            if code != 0 {
                assert_eq!(
                    finish_tool_report(code)
                        .unwrap_err()
                        .downcast_ref::<PipedExitCode>()
                        .unwrap()
                        .0,
                    code
                );
            }
        }
        let typed = TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::u8()),
            SchemaValue::U8(42),
        );
        let result = PublicInvocationResult::ToolSuccess {
            result: Some(public_typed_value(Some(typed.try_into().unwrap())).unwrap()),
        };
        assert_eq!(public_tool_exit_code(&result, false).unwrap(), 0);
        assert!(public_tool_exit_code(&result, true).is_err());
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn scalar_tool_observation_keeps_acceptance_without_resubmitting() {
        use super::{ToolCommandHandler, ToolOwner};
        use crate::client::GolemClients;
        use crate::config::{
            AuthenticationConfig, AuthenticationConfigWithSource, AuthenticationSource,
            ClientConfig, ProfileName,
        };
        use crate::error::{ToolInvocationObservationError, service::ServiceError};
        use crate::model::app_raw::{BuiltinServer, Server};
        use crate::model::environment::{
            ResolvedEnvironmentIdentity, ResolvedEnvironmentIdentitySource,
        };
        use golem_client::model::{NativeToolInvocationMode, NativeToolInvocationResponse};
        use golem_common::model::IdempotencyKey;
        use golem_common::model::account::{AccountEmail, AccountId};
        use golem_common::model::application::{ApplicationId, ApplicationName};
        use golem_common::model::environment::{
            Environment, EnvironmentId, EnvironmentName, EnvironmentRevision,
        };
        use poem::listener::{Acceptor, Listener};
        use serde_json::json;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let environment = Environment {
            id: EnvironmentId::new(),
            revision: EnvironmentRevision::INITIAL,
            application_id: ApplicationId::new(),
            application_name: ApplicationName("observation".into()),
            name: EnvironmentName("local".into()),
            diff_model_version: golem_common::base_model::diff::DIFF_MODEL_VERSION,
            compatibility_check: true,
            tool_compatibility_mode: Default::default(),
            version_check: true,
            security_overrides: false,
            owner_account_id: AccountId::new(),
            owner_account_email: AccountEmail::new("test@example.com"),
            current_deployment: None,
        };
        let owner = ToolOwner {
            application_name: environment.application_name.clone(),
            environment_name: environment.name.clone(),
            agent_id: None,
            environment: ResolvedEnvironmentIdentity {
                source: ResolvedEnvironmentIdentitySource::DefaultFromManifest,
                account_id: environment.owner_account_id,
                application_id: environment.application_id,
                application_name: environment.application_name.clone(),
                environment_id: environment.id,
                environment_name: environment.name.clone(),
                server_environment: environment,
            },
        };
        let final_key = uuid::Uuid::new_v4();
        let invocation_id = format!("tool:fixture.{final_key}");
        let receipt: NativeToolInvocationResponse = serde_json::from_value(json!({
            "invocationId": invocation_id, "idempotencyKey": final_key,
        }))
        .unwrap();
        let request_key = IdempotencyKey {
            value: "original-request-not-a-uuid".into(),
        };
        for scenario in [
            "recover",
            "exhaust",
            "denied",
            "invalid-result",
            "rejected-start",
        ] {
            let acceptor = poem::listener::TcpListener::bind("127.0.0.1:0")
                .into_acceptor()
                .await
                .unwrap();
            let port = acceptor.local_addr()[0].as_socket_addr().unwrap().port();
            let posts = Arc::new(AtomicUsize::new(0));
            let gets = Arc::new(AtomicUsize::new(0));
            let endpoint = poem::endpoint::make({
                let posts = posts.clone();
                let gets = gets.clone();
                let invocation_id = invocation_id.clone();
                let receipt = receipt.clone();
                let environment_id = owner.environment.environment_id.0;
                move |request| {
                    let path = request.uri().path();
                    let (status, body) = match (request.method().as_str(), path) {
                        (_, "/version") => (
                            200,
                            json!({"version":"1.2.3", "serverId":"https://id.example/golem"}),
                        ),
                        (_, "/v1/me/token") => (
                            200,
                            json!({
                                "id": uuid::Uuid::nil(), "accountId": uuid::Uuid::nil(),
                                "createdAt":"2026-01-01T00:00:00Z", "expiresAt":"2027-01-01T00:00:00Z",
                            }),
                        ),
                        ("POST", _) => {
                            assert_eq!(
                                path,
                                format!(
                                    "/v1/runtime/envs/{environment_id}/tools/fixture/invocations"
                                )
                            );
                            assert_eq!(
                                request.headers()["idempotency-key"],
                                "original-request-not-a-uuid"
                            );
                            posts.fetch_add(1, Ordering::SeqCst);
                            if scenario == "rejected-start" {
                                (
                                    403,
                                    json!({"code":"AUTH_FORBIDDEN", "error":"start denied"}),
                                )
                            } else {
                                (202, json!(receipt))
                            }
                        }
                        ("GET", _) => {
                            assert_eq!(
                                path,
                                format!(
                                    "/v1/runtime/envs/{environment_id}/invocations/{invocation_id}"
                                )
                            );
                            let read = gets.fetch_add(1, Ordering::SeqCst);
                            if scenario == "exhaust" || (scenario == "recover" && read == 0) {
                                (
                                    503,
                                    json!({"code":"UNAVAILABLE", "error":"observation unavailable"}),
                                )
                            } else if scenario == "denied" {
                                (
                                    403,
                                    json!({"code":"AUTH_FORBIDDEN", "error":"observation denied"}),
                                )
                            } else {
                                (
                                    200,
                                    json!({
                                        "summary": {
                                            "invocationId":invocation_id, "agentId":uuid::Uuid::nil(),
                                            "environmentId":environment_id, "state":"completed",
                                            "changedAt":"2026-01-01T00:00:00Z", "cancelRequested":false,
                                        },
                                        "result": if scenario == "invalid-result" { serde_json::Value::Null }
                                            else { json!({"type":"Tool", "result":{"type":"Success"}}) },
                                    }),
                                )
                            }
                        }
                        _ => panic!("unexpected request: {request:?}"),
                    };
                    async move {
                        poem::Response::builder()
                            .status(poem::http::StatusCode::from_u16(status).unwrap())
                            .content_type("application/json")
                            .body(body.to_string())
                    }
                }
            });
            let server = tokio::spawn(poem::Server::new_with_acceptor(acceptor).run(endpoint));
            let url = url::Url::parse(&format!("http://127.0.0.1:{port}")).unwrap();
            let clients = GolemClients::new(
                &ClientConfig::from_server(&Server::Builtin(BuiltinServer::Local), &url),
                Some("test-token".into()),
                &AuthenticationConfigWithSource {
                    authentication: AuthenticationConfig::static_builtin_local(),
                    source: AuthenticationSource::Profile(ProfileName::local()),
                },
                std::path::Path::new("."),
            )
            .await
            .unwrap();
            let result = ToolCommandHandler::invoke_tool_scalar(
                &clients,
                &owner,
                "fixture",
                vec![],
                None,
                &request_key,
                NativeToolInvocationMode::Await,
                None,
            )
            .await;
            server.abort();
            assert_eq!(posts.load(Ordering::SeqCst), 1, "{scenario}");
            match scenario {
                "recover" => {
                    let completed = result.unwrap();
                    assert_eq!(completed.invocation_id, invocation_id);
                    assert!(matches!(
                        completed.result,
                        Some(golem_client::model::NativeToolResult::Success(_))
                    ));
                    assert_eq!(gets.load(Ordering::SeqCst), 2);
                }
                "rejected-start" => {
                    let error = result.unwrap_err();
                    assert!(
                        error
                            .downcast_ref::<ToolInvocationObservationError>()
                            .is_none()
                    );
                    assert_eq!(gets.load(Ordering::SeqCst), 0);
                }
                _ => {
                    let error = result.unwrap_err();
                    let observation = error
                        .downcast_ref::<ToolInvocationObservationError>()
                        .unwrap();
                    assert_eq!(observation.response, receipt);
                    assert_eq!(observation.environment_id, owner.environment.environment_id);
                    assert_eq!(observation.request_idempotency_key, request_key.value);
                    if scenario == "invalid-result" {
                        assert!(observation.source.to_string().contains("without a result"));
                    } else {
                        assert!(
                            error
                                .chain()
                                .any(|cause| cause.downcast_ref::<ServiceError>().is_some())
                        );
                        assert!(observation.source.to_string().contains("observation"));
                    }
                    assert_eq!(
                        gets.load(Ordering::SeqCst),
                        if scenario == "exhaust" { 4 } else { 1 }
                    );
                }
            }
        }
    }

    #[test]
    fn raw_process_stderr_suppresses_tracing() {
        assert!(matches!(tracing_writer(), TracingWriter::Stderr(_)));
        for (stdout, stderr) in [(true, true), (false, true), (true, false), (false, false)] {
            let mut reservation = RawOutputReservation::new(true, true);
            assert!(matches!(tracing_writer(), TracingWriter::Sink(_)));
            {
                let _other_suppression = TracingSuppression::new();
                reservation.narrow_to(stdout, stderr);
                assert!(matches!(tracing_writer(), TracingWriter::Sink(_)));
            }
            assert_eq!(matches!(tracing_writer(), TracingWriter::Sink(_)), stderr);
        }
        assert!(matches!(tracing_writer(), TracingWriter::Stderr(_)));
    }
}
