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
use crate::error::PipedExitCode;
use crate::error::service::MapServiceError;
use crate::log::{
    LogOutput, Output, RawOutputReservation, TracingSuppression, discard_held_log,
    end_for_closed_output, eprint_line, is_closed_pipe, set_log_output,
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

    pub async fn handle_command(&self, subcommand: ToolSubcommand) -> anyhow::Result<()> {
        match subcommand {
            ToolSubcommand::List => self.cmd_list().await,
            ToolSubcommand::Get { tool_name } => self.cmd_get(tool_name).await,
            ToolSubcommand::Invoke(args) => self.cmd_invoke(args).await,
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

    async fn cmd_invoke(&self, args: ToolInvokeArgs) -> anyhow::Result<()> {
        let initialization_output = LogOutput::new(Output::BufferedUntilErr);
        let prepared = async {
            self.ctx.silence_app_context_init().await;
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
            let definition = self
                .describe_bound_tool(&owner, args.tool_name.as_str())
                .await?;
            let command = process::parse_command(
                &definition.definition,
                &args.tool_args,
                &Default::default(),
            )
            .map_err(anyhow::Error::msg)?;
            Ok::<_, anyhow::Error>((owner, command))
        }
        .await;
        let (owner, command) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                set_log_output(Output::Stderr);
                return Err(error);
            }
        };
        discard_held_log();
        drop(initialization_output);
        let (command_path, input, stdin, stdout, stderr, result_is_status) = {
            match command {
                ParsedProcessCommand::Help(help) => {
                    return self
                        .ctx
                        .log_handler()
                        .log_output(ToolInvokeHelpView { help });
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
        let key = match args.idempotency_key {
            Some(key) if key.value != "-" => key,
            _ => IdempotencyKey::fresh(),
        };
        let live = uses_shell_session(
            crate::command_handler::interactive::prompts_refused(),
            args.trigger,
            args.schedule_at.is_some(),
        );
        if live {
            let _raw_output_guard = RawOutputReservation::new(stdout, stderr);
            let _tracing_suppression = TracingSuppression::new();
            let report_destination = live_report_destination(stdout, stderr);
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
                    tool_name: args.tool_name.to_string(),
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
            let result = drive_native_tool_session_with_stop(
                session,
                reader.take(),
                &mut writer,
                &mut stderr_writer,
                cancelled,
                std::future::pending::<()>(),
                |_| {},
            )
            .await;
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    if matches!(&error,
                        golem_client::invocation_session::SessionTransportError::Io(io_error)
                        if io_error.kind() == std::io::ErrorKind::Interrupted)
                    {
                        bail!(PipedExitCode(130));
                    }
                    if let Some(accepted) = bindings.snapshot().accepted_invocation
                        && let Ok(invocation) = self
                            .ctx
                            .golem_clients()
                            .await?
                            .invocation
                            .get_invocation(
                                &owner.environment.environment_id.0,
                                &accepted.to_string(),
                                None,
                            )
                            .await
                        && invocation.summary.state
                            == golem_client::model::InvocationState::Cancelled
                    {
                        bail!(PipedExitCode(130));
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
            let exit_code = public_result_exit_code(&view.result, result_is_status)?;
            if report_destination == LiveReportDestination::Stderr {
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
                    eprint_line(rendered);
                }
                return finish_tool_status(exit_code);
            }
            if report_destination == LiveReportDestination::Suppress {
                return finish_tool_status(exit_code);
            }
            self.ctx.log_handler().log_output(view)?;
            return finish_tool_status(exit_code);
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
        let response = self
            .invoke_tool_scalar(
                &owner,
                args.tool_name.as_str(),
                command_path,
                input,
                &key,
                mode,
                args.schedule_at,
            )
            .await?;
        let cancelled = response.status == Some(golem_client::model::InvocationStatus::Cancelled)
            || matches!(response.result.as_ref(), Some(NativeToolResult::Failure(failure))
                if matches!(failure.error, golem_common::model::tool::SerializableToolRpcError::Cancelled));
        let failed = native_tool_result_failed(response.result.as_ref());
        self.ctx
            .log_handler()
            .log_output(ToolInvokeView { response })?;
        if cancelled {
            finish_tool_status(130)
        } else {
            finish_tool_report(failed)
        }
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
    pub(crate) async fn invoke_tool_scalar(
        &self,
        owner: &ToolOwner,
        tool_name: &str,
        command_path: Vec<String>,
        input: Option<ExternalTypedSchemaValue>,
        key: &IdempotencyKey,
        mode: NativeToolInvocationMode,
        schedule_at: Option<Timestamp>,
    ) -> anyhow::Result<NativeToolInvocationResponse> {
        let awaited = matches!(mode, NativeToolInvocationMode::Await);
        let clients = self.ctx.golem_clients().await?;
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
        while awaited && response.result.is_none() {
            if response.status == Some(golem_client::model::InvocationStatus::Cancelled) {
                response.result = Some(NativeToolResult::Failure(
                    golem_client::model::NativeToolFailure {
                        error: golem_common::model::tool::SerializableToolRpcError::Cancelled,
                    },
                ));
                break;
            }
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
            "typed tool input cannot contain streams; declared stdin attaches automatically",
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

fn public_tool_failed(result: &PublicInvocationResult) -> bool {
    matches!(result, PublicInvocationResult::ToolFailure { .. })
}

fn uses_shell_session(protocol_stdio: bool, trigger: bool, scheduled: bool) -> bool {
    !protocol_stdio && !trigger && !scheduled
}

fn public_result_exit_code(
    result: &PublicInvocationResult,
    result_is_status: bool,
) -> anyhow::Result<u8> {
    if matches!(result, PublicInvocationResult::ToolFailure { code, .. } if code == "cancelled") {
        return Ok(130);
    }
    if public_tool_failed(result) {
        return Ok(1);
    }
    let value = match result {
        PublicInvocationResult::ToolSuccess {
            result: Some(value),
        } => Some(crate::model::tool_invoke::session_result_value(value)?),
        _ => None,
    };
    Ok(
        process::render_result(true, result_is_status, value.as_ref())
            .map_err(anyhow::Error::msg)?
            .exit_code,
    )
}

fn finish_tool_status(exit_code: u8) -> anyhow::Result<()> {
    if exit_code == 0 {
        Ok(())
    } else {
        Err(anyhow!(PipedExitCode(exit_code)))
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
    match outcome {
        Some(InvocationOutcome::Tool(_))
            if !crate::command_handler::invocation::is_terminal(state) =>
        {
            Ok(None)
        }
        Some(InvocationOutcome::Tool(result)) => Ok(Some(result.result)),
        Some(InvocationOutcome::Failure(failure)) => bail!(failure.error),
        Some(InvocationOutcome::BackgroundFailure(failure)) => bail!(failure.error),
        Some(_) => bail!("invocation returned a non-tool outcome"),
        None if crate::command_handler::invocation::is_terminal(state) => {
            bail!("tool invocation ended in state {state} without a result")
        }
        None => Ok(None),
    }
}

fn native_tool_result_failed(result: Option<&NativeToolResult>) -> bool {
    matches!(result, Some(NativeToolResult::Failure(_)))
}

fn finish_tool_report(failed: bool) -> anyhow::Result<()> {
    if failed {
        Err(anyhow!(PipedExitCode(1)))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LiveReportDestination, finish_tool_report, finish_tool_status, live_report_destination,
        native_tool_result_failed, polled_tool_result, public_result_exit_code, public_tool_failed,
        public_typed_value, uses_shell_session,
    };
    use crate::error::PipedExitCode;
    use crate::log::{
        Output, RawOutputReservation, TracingSuppression, TracingWriter, reservation_aware_output,
        tracing_writer,
    };
    use golem_client::model::{NativeToolFailure, NativeToolResult, NativeToolSuccess};
    use golem_common::model::invocation_session_public::PublicInvocationResult;
    use golem_common::model::tool::SerializableToolRpcError;
    use golem_common::schema::{
        NamedFieldType, SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue,
    };
    use test_r::test;

    #[test]
    fn scalar_polling_stops_on_cancellation_and_terminal_failures() {
        use golem_client::model::{
            InvocationBackgroundFailure, InvocationFailure, InvocationOutcome, InvocationState,
            InvocationToolResult,
        };
        assert!(
            polled_tool_result(&InvocationState::Running, None)
                .unwrap()
                .is_none()
        );
        let success = NativeToolResult::Success(NativeToolSuccess { result: None });
        let outcome = InvocationOutcome::Tool(InvocationToolResult {
            result: success.clone(),
        });
        assert!(
            polled_tool_result(&InvocationState::Running, Some(outcome.clone()))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            polled_tool_result(&InvocationState::Completed, Some(outcome)).unwrap(),
            Some(success)
        );
        assert!(matches!(
            polled_tool_result(&InvocationState::Cancelled, None).unwrap(),
            Some(NativeToolResult::Failure(NativeToolFailure {
                error: SerializableToolRpcError::Cancelled,
            }))
        ));
        for state in [
            InvocationState::Completed,
            InvocationState::Failed,
            InvocationState::BackgroundFailed,
        ] {
            assert!(polled_tool_result(&state, None).is_err());
        }
        for outcome in [
            InvocationOutcome::Failure(InvocationFailure {
                error: "failed".to_string(),
            }),
            InvocationOutcome::BackgroundFailure(InvocationBackgroundFailure {
                error: "failed".to_string(),
                value: None,
            }),
        ] {
            assert_eq!(
                polled_tool_result(&InvocationState::Failed, Some(outcome))
                    .unwrap_err()
                    .to_string(),
                "failed"
            );
        }
    }

    #[test]
    fn management_tool_invocations_never_select_process_stdio() {
        for trigger in [false, true] {
            for scheduled in [false, true] {
                assert!(!uses_shell_session(true, trigger, scheduled));
            }
        }
        assert!(uses_shell_session(false, false, false));
        assert!(!uses_shell_session(false, true, false));
        assert!(!uses_shell_session(false, false, true));
    }

    #[test]
    fn command_exit_status_is_not_reduced_to_a_boolean() {
        use golem_schema::IntoTypedSchemaValue;
        for exit_code in [0, 1, 7, 130, 255] {
            let value = golem_schema::tool::ProcessExitStatus { exit_code }
                .into_typed_schema_value()
                .unwrap();
            let result = PublicInvocationResult::ToolSuccess {
                result: Some(value.try_into().unwrap()),
            };
            assert_eq!(public_result_exit_code(&result, true).unwrap(), exit_code);
            assert_eq!(
                finish_tool_status(exit_code)
                    .err()
                    .and_then(|error| error.downcast_ref::<PipedExitCode>().map(|exit| exit.0)),
                (exit_code != 0).then_some(exit_code)
            );
        }
    }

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
        assert_eq!(
            live_report_destination(false, false),
            LiveReportDestination::Stdout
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
            let _reservation = RawOutputReservation::new(true, true);
            assert_eq!(reservation_aware_output(Output::Stdout), Output::None);
            assert_eq!(reservation_aware_output(Output::Stderr), Output::None);
        }
    }

    #[test]
    fn observed_structured_tool_failure_uses_failure_exit_status() {
        let public_success = PublicInvocationResult::ToolSuccess { result: None };
        let public_failure = PublicInvocationResult::ToolFailure {
            code: "custom-error".to_string(),
            message: Some("broken".to_string()),
            custom_error: None,
        };
        let native_success = NativeToolResult::Success(NativeToolSuccess { result: None });
        let native_failure = NativeToolResult::Failure(NativeToolFailure {
            error: SerializableToolRpcError::ProtocolError("broken".to_string()),
        });

        assert!(!public_tool_failed(&public_success));
        assert!(public_tool_failed(&public_failure));
        assert!(!native_tool_result_failed(Some(&native_success)));
        assert!(native_tool_result_failed(Some(&native_failure)));
        assert!(!native_tool_result_failed(None));
        let cancelled = PublicInvocationResult::ToolFailure {
            code: "cancelled".to_string(),
            message: None,
            custom_error: None,
        };
        assert_eq!(public_result_exit_code(&cancelled, false).unwrap(), 130);
        assert!(finish_tool_report(false).is_ok());
        let error = finish_tool_report(true).unwrap_err();
        assert_eq!(
            error.downcast_ref::<PipedExitCode>().map(|exit| exit.0),
            Some(1)
        );

        for (raw_stdout, raw_stderr) in [(true, false), (false, true), (true, true)] {
            let _destination = live_report_destination(raw_stdout, raw_stderr);
            assert_eq!(
                finish_tool_report(public_tool_failed(&public_failure))
                    .unwrap_err()
                    .downcast_ref::<PipedExitCode>()
                    .map(|exit| exit.0),
                Some(1)
            );
        }
    }

    #[test]
    fn raw_process_stderr_suppresses_tracing() {
        assert!(matches!(tracing_writer(), TracingWriter::Stderr(_)));
        {
            let _suppression = TracingSuppression::new();
            assert!(matches!(tracing_writer(), TracingWriter::Sink(_)));
        }
        assert!(matches!(tracing_writer(), TracingWriter::Stderr(_)));
    }
}
