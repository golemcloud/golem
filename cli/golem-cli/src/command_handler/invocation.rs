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

use crate::call_tree::CallTreeWalk;
use crate::command::invocation::{
    InvocationKindArg, InvocationSelector, InvocationStateArg, InvocationSubcommand,
};
use crate::command_handler::Handlers;
use crate::context::Context;
use crate::error::service::MapServiceError;
use crate::error::{NonSuccessfulExit, PipedExitCode};
use crate::log::log_error;
use crate::model::agent::RawAgentId;
use crate::model::agent::oplog::AgentOplogPageView;
use crate::model::environment::EnvironmentResolveMode;
use crate::model::invocation::{
    InvocationCancelView, InvocationControlAction, InvocationControlView, InvocationGetMatchesView,
    InvocationGetView, InvocationListView, InvocationTraceView,
};
use crate::model::oplog_diff::InvocationDiffView;
use crate::model::timeline::InvocationTimelineView;
use crate::oplog_diff::{DiffAlignment, DiffCursor, DiffOperand};
use crate::oplog_export::export::DEFAULT_MAX_ENTRY_BYTES;
use anyhow::{anyhow, bail};
use golem_client::api::InvocationClient;
use golem_client::model::{InvocationKind, InvocationState};
use golem_common::model::oplog::{OplogCursor, OplogInclude, PublicOplogPageEntry};
use golem_common::model::{AgentId, OwnedInvocationId};
use jiff::Timestamp;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// The exit code of `invocation get` for a cancelled invocation, as for an interrupted command.
const CANCELLED_EXIT: u8 = 130;

pub struct InvocationCommandHandler {
    ctx: Arc<Context>,
}

impl InvocationCommandHandler {
    pub fn new(ctx: Arc<Context>) -> Self {
        Self { ctx }
    }

    pub async fn handle_command(&self, command: InvocationSubcommand) -> anyhow::Result<()> {
        match command {
            InvocationSubcommand::Get {
                selector,
                show_claims,
            } => self.cmd_get(selector, show_claims).await,
            InvocationSubcommand::List {
                agent,
                operation,
                status,
                kind,
                since,
                until,
                page_size,
                cursor,
            } => {
                self.cmd_list(
                    agent, operation, status, kind, since, until, page_size, cursor,
                )
                .await
            }
            InvocationSubcommand::Cancel { selector, r#await } => {
                self.cmd_cancel(selector, r#await).await
            }
            InvocationSubcommand::Interrupt { invocation_id } => {
                self.cmd_control(invocation_id, InvocationControlAction::Interrupt)
                    .await
            }
            InvocationSubcommand::Resume { invocation_id } => {
                self.cmd_control(invocation_id, InvocationControlAction::Resume)
                    .await
            }
            InvocationSubcommand::Oplog {
                invocation_id,
                from,
                count,
                cursor,
                show_claims,
            } => {
                self.cmd_oplog(invocation_id, from, count, cursor, show_claims)
                    .await
            }
            InvocationSubcommand::Trace {
                invocation_id,
                max_nodes,
            } => self.cmd_trace(invocation_id, max_nodes).await,
            InvocationSubcommand::Timeline {
                invocation_id,
                cursor,
            } => self.cmd_timeline(invocation_id, cursor).await,
            InvocationSubcommand::Diff {
                a,
                b,
                align,
                cursor,
            } => {
                self.cmd_diff(a, b, align, cursor.map(|cursor| *cursor))
                    .await
            }
        }
    }

    async fn cmd_trace(&self, invocation_id: String, max_nodes: u32) -> anyhow::Result<()> {
        let invocation_id = invocation_id
            .parse::<OwnedInvocationId>()
            .map_err(|error| anyhow!(error))?;
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;
        let clients = self.ctx.golem_clients().await?;
        let tree = CallTreeWalk {
            reads: &clients.worker,
            range_reads: &clients.worker_range_reads,
            environment_id: environment.environment_id.0,
            max_nodes: max_nodes as usize,
            page_size: self.ctx.http_batch_size(),
            max_entry_bytes: DEFAULT_MAX_ENTRY_BYTES,
        }
        .walk(&invocation_id)
        .await?;
        self.ctx
            .log_handler()
            .log_output(InvocationTraceView(tree))?;
        Ok(())
    }

    async fn cmd_get(&self, selector: InvocationSelector, show_claims: bool) -> anyhow::Result<()> {
        let (environment_id, invocation_ids) = self.resolve_all(selector).await?;
        let clients = self.ctx.golem_clients().await?;
        let mut invocations = Vec::with_capacity(invocation_ids.len());
        for invocation_id in &invocation_ids {
            invocations.push(
                clients
                    .invocation
                    .get_invocation(
                        &environment_id,
                        invocation_id,
                        show_claims.then_some(&golem_common::model::oplog::OplogInclude::Claims),
                    )
                    .await
                    .map_service_error()?,
            );
        }
        let cancelled = invocations
            .iter()
            .any(|invocation| invocation.summary.state == InvocationState::Cancelled);
        if invocations.len() == 1 {
            self.ctx
                .log_handler()
                .log_output(InvocationGetView(invocations.remove(0)))?;
        } else {
            self.ctx
                .log_handler()
                .log_output(InvocationGetMatchesView {
                    invocations: invocations.into_iter().map(InvocationGetView).collect(),
                })?;
        }
        if cancelled {
            bail!(PipedExitCode(CANCELLED_EXIT));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn cmd_list(
        &self,
        agent: RawAgentId,
        operation: Option<String>,
        status: Vec<InvocationStateArg>,
        kind: Option<InvocationKindArg>,
        since: Option<Timestamp>,
        until: Option<Timestamp>,
        page_size: Option<u32>,
        cursor: Option<String>,
    ) -> anyhow::Result<()> {
        let (environment_id, agent_id) = self.resolve_agent(agent).await?;
        let states = status.into_iter().map(state).collect::<Vec<_>>();
        let clients = self.ctx.golem_clients().await?;
        let page = clients
            .invocation
            .list_invocations(
                &environment_id,
                &agent_id.0,
                operation.as_deref(),
                (!states.is_empty()).then_some(states.as_slice()),
                kind.map(self::kind).as_ref(),
                since.as_ref(),
                until.as_ref(),
                page_size,
                cursor.as_deref(),
            )
            .await
            .map_service_error()?;
        self.ctx
            .log_handler()
            .log_output(InvocationListView(page))?;
        Ok(())
    }

    async fn cmd_cancel(&self, selector: InvocationSelector, wait: bool) -> anyhow::Result<()> {
        let (environment_id, invocation_id) = self.resolve(selector).await?;
        let clients = self.ctx.golem_clients().await?;
        let mut summary = clients
            .invocation
            .cancel_invocation(&environment_id, &invocation_id)
            .await
            .map_service_error()?;
        if wait {
            let mut delay = Duration::from_millis(100);
            // A recorded result can still turn into `background-failed` until the invocation's
            // background work ends, which is also when its cancel request ends.
            while summary.cancel_requested || !is_terminal(&summary.state) {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(2));
                summary = clients
                    .invocation
                    .get_invocation(&environment_id, &invocation_id, None)
                    .await
                    .map_service_error()?
                    .summary;
            }
        }
        let failed = matches!(
            summary.state,
            InvocationState::Failed | InvocationState::BackgroundFailed
        );
        self.ctx
            .log_handler()
            .log_output(InvocationCancelView(summary))?;
        if wait && failed {
            bail!(NonSuccessfulExit);
        }
        Ok(())
    }

    async fn cmd_control(
        &self,
        invocation_id: String,
        action: InvocationControlAction,
    ) -> anyhow::Result<()> {
        let environment_id = self.resolve_id(&invocation_id).await?;
        let clients = self.ctx.golem_clients().await?;
        match action {
            InvocationControlAction::Interrupt => clients
                .invocation
                .interrupt_tool_invocation(&environment_id, &invocation_id)
                .await
                .map_service_error()?,
            InvocationControlAction::Resume => clients
                .invocation
                .resume_tool_invocation(&environment_id, &invocation_id)
                .await
                .map_service_error()?,
        };
        self.ctx.log_handler().log_output(InvocationControlView {
            invocation_id,
            action,
        })
    }

    async fn cmd_oplog(
        &self,
        invocation_id: String,
        from: Option<u64>,
        count: Option<u64>,
        cursor: Option<OplogCursor>,
        show_claims: bool,
    ) -> anyhow::Result<()> {
        let environment_id = self.resolve_id(&invocation_id).await?;
        let page = self
            .ctx
            .golem_clients()
            .await?
            .invocation
            .get_tool_invocation_oplog(
                &environment_id,
                &invocation_id,
                from,
                count.unwrap_or(self.ctx.http_batch_size()),
                cursor.as_ref(),
                show_claims.then_some(&OplogInclude::Claims),
            )
            .await
            .map_service_error()?;
        self.ctx.log_handler().log_output(AgentOplogPageView {
            entries: page
                .entries
                .into_iter()
                .map(|entry| match entry {
                    PublicOplogPageEntry::Included(entry) => entry.into(),
                    PublicOplogPageEntry::Omitted(entry) => entry.into(),
                })
                .collect(),
            cursor: page.next.map(|cursor| cursor.to_string()),
        })
    }

    async fn cmd_timeline(
        &self,
        invocation_id: String,
        cursor: Option<crate::timeline::TimelineCursor>,
    ) -> anyhow::Result<()> {
        let invocation_id = invocation_id
            .parse::<OwnedInvocationId>()
            .map_err(|error| anyhow!(error))?;
        let Some(agent_id) = invocation_id.agent_id() else {
            bail!("the timeline of a standalone tool invocation is not available yet");
        };
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;
        let page = crate::timeline::read_timeline_page(
            &self.ctx.golem_clients().await?.worker,
            &environment.environment_id,
            agent_id,
            Some(invocation_id.id()),
            cursor.as_ref(),
            self.ctx.http_batch_size(),
        )
        .await?;
        self.ctx
            .log_handler()
            .log_output(InvocationTimelineView(page.into()))
    }

    async fn cmd_diff(
        &self,
        a: String,
        b: String,
        align: DiffAlignment,
        cursor: Option<DiffCursor>,
    ) -> anyhow::Result<()> {
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;
        let mut operands = Vec::new();
        for invocation_id in [a, b] {
            let invocation_id = invocation_id
                .parse::<OwnedInvocationId>()
                .map_err(|error| anyhow!(error))?;
            let Some(agent_id) = invocation_id.agent_id() else {
                bail!("the diff of a standalone tool invocation is not available yet");
            };
            operands.push(DiffOperand {
                environment_id: environment.environment_id,
                agent_id: *agent_id,
                invocation: Some(invocation_id.id()),
            });
        }
        let page = crate::oplog_diff::read_diff_page(
            &self.ctx.golem_clients().await?.worker,
            &operands[0],
            &operands[1],
            align,
            cursor.as_ref(),
            self.ctx.http_batch_size(),
        )
        .await?;
        self.ctx
            .log_handler()
            .log_output(InvocationDiffView(page.into()))
    }

    /// The environment and the invocation ID that a selector names. A key that several
    /// operations used is ambiguous here.
    async fn resolve(&self, selector: InvocationSelector) -> anyhow::Result<(Uuid, String)> {
        let (environment_id, mut invocation_ids) = self.resolve_all(selector).await?;
        if invocation_ids.len() == 1 {
            return Ok((environment_id, invocation_ids.remove(0)));
        }
        bail!(
            "the idempotency key was used for more than one operation of the agent; select one \
             with --method, as `golem invocation get` lists them"
        )
    }

    /// The environment and every invocation ID that a selector names: one for an invocation
    /// ID, and one per operation that used the key for `--agent` and `--idempotency-key`.
    async fn resolve_all(
        &self,
        selector: InvocationSelector,
    ) -> anyhow::Result<(Uuid, Vec<String>)> {
        let InvocationSelector {
            invocation_id,
            agent,
            idempotency_key,
            method,
            tool,
            command,
        } = selector;
        if let Some(invocation_id) = invocation_id {
            let environment_id = self.resolve_id(&invocation_id).await?;
            return Ok((environment_id, vec![invocation_id]));
        }
        let Some(idempotency_key) = idempotency_key else {
            bail!(
                "select an invocation by its ID, or by --actor or --function and --idempotency-key"
            );
        };
        let (environment_id, agent_id) = if let Some(agent) = agent {
            let (environment_id, agent_id) = self.resolve_agent(agent).await?;
            (environment_id, Some(agent_id))
        } else {
            let environment = self
                .ctx
                .environment_handler()
                .resolve_environment(EnvironmentResolveMode::Any)
                .await?;
            (environment.environment_id.0, None)
        };
        let clients = self.ctx.golem_clients().await?;
        let found = clients
            .invocation
            .lookup_invocations(
                &environment_id,
                agent_id.as_ref().map(|id| &id.0),
                tool.as_deref(),
                command.as_deref(),
                method.as_deref(),
                &idempotency_key,
            )
            .await
            .map_service_error_not_found_as_opt()?
            .map(|found| found.invocations)
            .unwrap_or_default();
        if found.is_empty() {
            log_error(format!(
                "No invocation matches the idempotency key {idempotency_key}"
            ));
            bail!(NonSuccessfulExit)
        }
        Ok((
            environment_id,
            found
                .into_iter()
                .map(|invocation| invocation.invocation_id)
                .collect(),
        ))
    }

    async fn resolve_id(&self, invocation_id: &str) -> anyhow::Result<Uuid> {
        invocation_id
            .parse::<OwnedInvocationId>()
            .map_err(|error| anyhow!(error))?;
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;
        Ok(environment.environment_id.0)
    }

    /// The environment of an agent, and its agent ID.
    async fn resolve_agent(&self, agent: RawAgentId) -> anyhow::Result<(Uuid, AgentId)> {
        self.ctx.silence_app_context_init().await;
        let agent_handler = self.ctx.agent_handler();
        let agent_id_match = agent_handler.match_agent_id(agent).await?;
        let agent_id = agent_handler.agent_id_of(&agent_id_match).await?;
        Ok((agent_id_match.environment.environment_id.0, agent_id))
    }
}

fn state(state: InvocationStateArg) -> InvocationState {
    match state {
        InvocationStateArg::Scheduled => InvocationState::Scheduled,
        InvocationStateArg::Pending => InvocationState::Pending,
        InvocationStateArg::Running => InvocationState::Running,
        InvocationStateArg::Waiting => InvocationState::Waiting,
        InvocationStateArg::Retrying => InvocationState::Retrying,
        InvocationStateArg::Interrupted => InvocationState::Interrupted,
        InvocationStateArg::Completed => InvocationState::Completed,
        InvocationStateArg::BackgroundFailed => InvocationState::BackgroundFailed,
        InvocationStateArg::Failed => InvocationState::Failed,
        InvocationStateArg::Cancelled => InvocationState::Cancelled,
    }
}

fn kind(kind: InvocationKindArg) -> InvocationKind {
    match kind {
        InvocationKindArg::Method => InvocationKind::Method,
        InvocationKindArg::Constructor => InvocationKind::Constructor,
        InvocationKindArg::Tool => InvocationKind::Tool,
    }
}

/// Whether the invocation has ended: no later state follows.
pub fn is_terminal(state: &InvocationState) -> bool {
    matches!(
        state,
        InvocationState::Completed
            | InvocationState::BackgroundFailed
            | InvocationState::Failed
            | InvocationState::Cancelled
    )
}
