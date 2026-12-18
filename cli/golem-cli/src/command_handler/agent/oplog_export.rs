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

//! `golem agent oplog --obfuscate`: the export over the REST oplog reads of the CLI.

use crate::command::shared_args::{OplogExportArgs, OplogViewerArgs};
use crate::command_handler::Handlers;
use crate::command_handler::agent::STATIC_VIEWER_ENTRY_WARNING_THRESHOLD;
use crate::command_handler::agent::oplog_serve::open_in_browser;
use crate::command_handler::log::CommandOutput;
use crate::context::Context;
use crate::error::service::{MapServiceError, ServiceError, ServiceErrorKind};
use crate::fs;
use crate::log::{LogColorize, log_action, log_warn, logln};
use crate::model::agent::RawAgentId;
use crate::model::agent::oplog_export_view::{
    AgentOplogExportAgentView, AgentOplogExportCoverageView, AgentOplogExportEntryView,
    AgentOplogExportHeaderView, AgentOplogExportLinkView, OplogGraphCollector,
};
use crate::model::agent::oplog_html::OplogExportHtmlWriter;
use crate::model::text_format::TextOutput;
use crate::oplog_export::export::{
    OplogExportError, OplogExportOptions, OplogExportSink, OplogPage, OplogRange, OplogRangePage,
    OplogReads, ReadError, export_oplog, export_oplog_range,
};
use crate::oplog_export::graph::{FollowOptions, OplogReadsFactory, export_graph};
use crate::oplog_export::model::{
    OplogExportCoverage, OplogExportHeader, OplogExportReport, ReportAgentDocument, ReportEntry,
    ReportLink,
};
use crate::oplog_export::obfuscator::{ExportMode, KeepFlags, TokenKey};
use async_trait::async_trait;
use golem_client::api::WorkerClient;
use golem_common::base_model::api::error_code;
use golem_common::model::AgentId;
use golem_common::model::component::ComponentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::{OplogCursor, OplogScanAllowance, PublicOplogEntryWithIndex};
use jiff::Timestamp;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

/// The oplog reads of one agent through the worker service.
pub struct RestOplogReads {
    pub ctx: Arc<Context>,
    pub environment_id: EnvironmentId,
    pub agent_id: AgentId,
}

#[async_trait]
impl OplogReads for RestOplogReads {
    async fn read_page(
        &self,
        from: Option<u64>,
        count: u64,
        cursor: Option<&OplogCursor>,
        query: Option<&str>,
        expected_fingerprint: Option<Uuid>,
    ) -> Result<OplogPage, ReadError> {
        let clients = self.ctx.golem_clients().await.map_err(read_failed)?;
        let response = clients
            .worker
            .get_oplog(
                &self.environment_id.0,
                &self.agent_id.0,
                from,
                count,
                cursor,
                query,
                // An export never asks for claims.
                None,
                expected_fingerprint.as_ref(),
                None,
                None,
                None,
            )
            .await
            .map_service_error()
            .map_err(read_failed)?;
        Ok(OplogPage {
            entries: response.entries,
            next: response.next,
            last_index: response.last_index,
        })
    }

    async fn read_range_page(
        &self,
        from: u64,
        to: u64,
        count: u64,
        cursor: Option<&OplogCursor>,
        allowance: Option<OplogScanAllowance>,
        expected_fingerprint: Option<Uuid>,
    ) -> Result<OplogRangePage, ReadError> {
        let clients = self.ctx.golem_clients().await.map_err(read_failed)?;
        let response = clients
            .worker_range_reads
            .get_oplog(
                &self.environment_id.0,
                &self.agent_id.0,
                Some(from),
                count,
                cursor,
                None,
                // An export never asks for claims.
                None,
                expected_fingerprint.as_ref(),
                Some(to),
                allowance.map(|allowance| allowance.entries),
                allowance.map(|allowance| allowance.millis),
            )
            .await
            .map_service_error()
            .map_err(read_failed)?;
        let scan = response
            .scan
            .ok_or_else(|| ReadError::Other(OplogExportError::RangePageInvalid.into()))?;
        Ok(OplogRangePage {
            entries: response.entries,
            next: response.next,
            scan,
        })
    }

    async fn read_entry(
        &self,
        oplog_index: u64,
        component_revision: ComponentRevision,
        expected_fingerprint: Option<Uuid>,
    ) -> Result<PublicOplogEntryWithIndex, ReadError> {
        let clients = self.ctx.golem_clients().await.map_err(read_failed)?;
        Ok(clients
            .worker
            .get_oplog_entry(
                &self.environment_id.0,
                &self.agent_id.0,
                oplog_index,
                Some(component_revision.into()),
                // An export never asks for claims.
                None,
                expected_fingerprint.as_ref(),
            )
            .await
            .map_service_error()
            .map_err(read_failed)?)
    }
}

/// The error of a failed read of the export: [`ReadError::Unavailable`] for a 403 or a 404, else
/// a fixed text with the HTTP status, if any. The raw error stays out of the report and the
/// command output, because its text can quote the agent ID, the component and environment IDs
/// or other upstream text. A debug log shows it on the user's own terminal, for example to tell
/// an auth, TLS or DNS failure apart.
pub fn read_failed(error: impl Into<anyhow::Error>) -> ReadError {
    let error = error.into();
    tracing::debug!(
        error = format!("{error:#}"),
        "Failed to read the oplog for the export"
    );
    let service_error = error.downcast_ref::<ServiceError>();
    if service_error.and_then(ServiceError::error_code) == Some(error_code::STALE_CURSOR) {
        return ReadError::Other(OplogExportError::StaleCursor.into());
    }
    let status = service_error.and_then(|error| match &error.kind {
        ServiceErrorKind::ErrorResponse(response) => Some(response.status_code),
        ServiceErrorKind::UnexpectedResponse { status_code, .. } => Some(*status_code),
        ServiceErrorKind::ReqwestError(error) => error.status().map(|status| status.as_u16()),
        ServiceErrorKind::MiddlewareError(_)
        | ServiceErrorKind::ReqwestHeaderError(_)
        | ServiceErrorKind::SerdeError(_) => None,
    });
    match status {
        Some(status @ (403 | 404)) => ReadError::Unavailable { status },
        Some(status) => ReadError::Other(OplogExportError::ReadFailed { status }.into()),
        None => ReadError::Other(OplogExportError::ReadFailedWithoutResponse.into()),
    }
}

pub fn export_options(
    export: &OplogExportArgs,
    from: Option<u64>,
    query: Option<String>,
    page_size: u64,
) -> OplogExportOptions {
    OplogExportOptions {
        keep: KeepFlags {
            scalars: export.keep_scalars,
            shape: export.keep_shape,
            error_text: export.keep_error_text,
        },
        max_entry_bytes: export.max_entry_bytes,
        from,
        query,
        page_size,
        cli_version: crate::version().to_string(),
        generated_at: Timestamp::now().to_string(),
    }
}

/// Prints the documents of the export of one agent and writes its HTML page.
struct CliExportSink {
    ctx: Arc<Context>,
    print: bool,
    html_path: Option<PathBuf>,
    html: Option<OplogExportHtmlWriter>,
    entry_count: usize,
}

impl OplogExportSink for CliExportSink {
    fn header(&mut self, header: &OplogExportHeader) -> anyhow::Result<()> {
        if let Some(path) = &self.html_path {
            let mut writer = OplogExportHtmlWriter::create(path, &header.root.label())?;
            writer.header(header)?;
            self.html = Some(writer);
        }
        if self.print {
            self.ctx
                .log_handler()
                .log_output(AgentOplogExportHeaderView(header.clone()))?;
        }
        Ok(())
    }

    fn agent(&mut self, _agent: &ReportAgentDocument) -> anyhow::Result<()> {
        anyhow::bail!("the export of one agent gave an agent document")
    }

    fn link(&mut self, _link: &ReportLink) -> anyhow::Result<()> {
        anyhow::bail!("the export of one agent gave a link document")
    }

    fn entry(&mut self, entry: &ReportEntry) -> anyhow::Result<()> {
        if let Some(writer) = &mut self.html {
            writer.entry(entry)?;
        }
        self.entry_count += 1;
        if self.print {
            self.ctx
                .log_handler()
                .log_output(AgentOplogExportEntryView(entry.clone()))?;
        }
        Ok(())
    }

    fn coverage(&mut self, coverage: &OplogExportCoverage) -> anyhow::Result<()> {
        if let Some(writer) = self.html.take() {
            writer.finish(coverage)?;
        }
        if self.print {
            self.ctx
                .log_handler()
                .log_output(AgentOplogExportCoverageView(coverage.clone()))?;
        }
        Ok(())
    }
}

/// What a graph export prints.
pub(crate) enum GraphPrint {
    Nothing,
    /// The text output, after the walk: it needs the whole graph.
    Text,
    /// Each JSON or YAML document as the walk gives it.
    Documents(Arc<Context>),
}

/// Prints the documents of a graph export and collects them for its text output and its HTML
/// page.
pub(crate) struct CliGraphSink {
    print: GraphPrint,
    header: Option<OplogExportHeader>,
    collector: Option<OplogGraphCollector>,
    coverage: Option<OplogExportCoverage>,
}

impl CliGraphSink {
    pub(crate) fn new(print: GraphPrint, html: bool) -> Self {
        let collect = html || matches!(print, GraphPrint::Text);
        Self {
            print,
            header: None,
            collector: collect.then(OplogGraphCollector::default),
            coverage: None,
        }
    }

    fn print_document(&self, output: impl CommandOutput) -> anyhow::Result<()> {
        match &self.print {
            GraphPrint::Documents(ctx) => ctx.log_handler().log_output(output),
            GraphPrint::Nothing | GraphPrint::Text => Ok(()),
        }
    }
}

impl OplogExportSink for CliGraphSink {
    fn header(&mut self, header: &OplogExportHeader) -> anyhow::Result<()> {
        self.header = Some(header.clone());
        self.print_document(AgentOplogExportHeaderView(header.clone()))
    }

    fn agent(&mut self, agent: &ReportAgentDocument) -> anyhow::Result<()> {
        if let Some(collector) = &mut self.collector {
            collector.agent(agent);
        }
        self.print_document(AgentOplogExportAgentView(agent.clone()))
    }

    fn link(&mut self, link: &ReportLink) -> anyhow::Result<()> {
        if let Some(collector) = &mut self.collector {
            collector.link(link)?;
        }
        self.print_document(AgentOplogExportLinkView(link.clone()))
    }

    fn entry(&mut self, entry: &ReportEntry) -> anyhow::Result<()> {
        if let Some(collector) = &mut self.collector {
            collector.entry(entry)?;
        }
        self.print_document(AgentOplogExportEntryView(entry.clone()))
    }

    fn coverage(&mut self, coverage: &OplogExportCoverage) -> anyhow::Result<()> {
        self.print_document(AgentOplogExportCoverageView(coverage.clone()))?;
        if let (GraphPrint::Text, Some(header), Some(collector)) =
            (&self.print, &self.header, &self.collector)
        {
            AgentOplogExportHeaderView(header.clone()).log();
            for line in collector.text_lines(coverage) {
                logln(line);
            }
        }
        self.coverage = Some(coverage.clone());
        Ok(())
    }
}

/// Runs a graph export into `sink`. With `html_path`, it writes the page of all agents after
/// the export succeeded: a failed export creates no file and leaves an existing one unchanged.
/// Returns the number of agents and entries of the page.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn export_graph_page<F: OplogReadsFactory>(
    factory: &F,
    environment_id: EnvironmentId,
    agent_id: AgentId,
    mode: ExportMode<'static>,
    options: OplogExportOptions,
    follow: FollowOptions,
    sink: &mut CliGraphSink,
    html_path: Option<&Path>,
) -> anyhow::Result<(usize, usize)> {
    export_graph(
        factory,
        environment_id,
        agent_id,
        mode,
        options,
        follow,
        sink,
    )
    .await?;
    let Some(html_path) = html_path else {
        return Ok((0, 0));
    };
    let (Some(header), Some(collector), Some(coverage)) =
        (&sink.header, &sink.collector, &sink.coverage)
    else {
        anyhow::bail!("the graph export gave no coverage");
    };
    let mut writer = OplogExportHtmlWriter::create(html_path, &header.root.label())?;
    writer.header(header)?;
    writer.agents(collector.agents())?;
    writer.finish(coverage)?;
    Ok((collector.agents().len(), collector.entry_count()))
}

/// Makes the oplog reads of each agent of a graph export through the worker service.
struct RestOplogReadsFactory {
    ctx: Arc<Context>,
}

impl OplogReadsFactory for RestOplogReadsFactory {
    type Reads = RestOplogReads;

    fn for_agent(&self, environment_id: EnvironmentId, agent_id: AgentId) -> RestOplogReads {
        RestOplogReads {
            ctx: self.ctx.clone(),
            environment_id,
            agent_id,
        }
    }
}

/// Exports the oplog of one agent and of the agents that its links reach to stdout: obfuscated
/// with `obfuscate`, else in clear. With `--html`, it writes the page of all agents.
pub async fn cmd_oplog_graph_export(
    ctx: Arc<Context>,
    environment_id: EnvironmentId,
    agent_id: AgentId,
    options: OplogExportOptions,
    follow: FollowOptions,
    obfuscate: bool,
    viewer: OplogViewerArgs,
) -> anyhow::Result<()> {
    let mode = if obfuscate {
        ExportMode::Tokens(TokenKey::process())
    } else {
        ExportMode::Raw
    };
    let print = if ctx.format().is_structured() {
        GraphPrint::Documents(ctx.clone())
    } else if viewer.html.is_none() {
        GraphPrint::Text
    } else {
        GraphPrint::Nothing
    };
    let mut sink = CliGraphSink::new(print, viewer.html.is_some());
    let (agent_count, entry_count) = export_graph_page(
        &RestOplogReadsFactory { ctx },
        environment_id,
        agent_id,
        mode,
        options,
        follow,
        &mut sink,
        viewer.html.as_deref(),
    )
    .await?;

    if let Some(html_path) = viewer.html {
        log_action(
            "Generated",
            format!(
                "{} HTML oplog report with {agent_count} agents and {entry_count} entries: {}",
                if obfuscate { "obfuscated" } else { "raw" },
                html_path.display().to_string().log_color_highlight()
            ),
        );
        if entry_count > STATIC_VIEWER_ENTRY_WARNING_THRESHOLD {
            log_warn(format!(
                "The page embeds {entry_count} entries; large pages are slow to open. Use a smaller {} depth or {} to export fewer agents.",
                "--follow-rpc".log_color_highlight(),
                "--max-agents".log_color_highlight()
            ));
        }
        if viewer.open {
            open_html(&html_path)?;
        }
    }
    Ok(())
}

fn open_html(html_path: &Path) -> anyhow::Result<()> {
    let absolute = fs::absolute_lexical_path(html_path)?;
    match url::Url::from_file_path(&absolute) {
        Ok(file_url) => open_in_browser(file_url.as_str()),
        Err(()) => log_warn(format!(
            "Could not build a file URL for {}",
            absolute.display()
        )),
    }
    Ok(())
}

/// Exports the obfuscated oplog of one agent to stdout and, with `--html`, to a viewer page.
pub async fn cmd_oplog_export(
    ctx: Arc<Context>,
    environment_id: EnvironmentId,
    agent_id: AgentId,
    options: OplogExportOptions,
    viewer: OplogViewerArgs,
) -> anyhow::Result<()> {
    let print = viewer.html.is_none() || ctx.format().is_structured();
    let reads = RestOplogReads {
        ctx: ctx.clone(),
        environment_id,
        agent_id,
    };
    let mut sink = CliExportSink {
        ctx: ctx.clone(),
        print,
        html_path: viewer.html.clone(),
        html: None,
        entry_count: 0,
    };
    export_oplog(
        reads,
        ExportMode::Tokens(TokenKey::process()),
        options,
        &mut sink,
    )
    .await?;

    if let Some(html_path) = viewer.html {
        log_action(
            "Generated",
            format!(
                "obfuscated HTML oplog report with {} entries: {}",
                sink.entry_count,
                html_path.display().to_string().log_color_highlight()
            ),
        );
        if viewer.open {
            open_html(&html_path)?;
        }
    }
    Ok(())
}

/// Builds one bounded obfuscated report of the range `range` of the oplog of `agent_id`, in
/// memory. The report holds no state after the call: each call pins the root again and starts
/// with the whole scan allowance of the server.
pub async fn oplog_export_report(
    ctx: Arc<Context>,
    agent_id: RawAgentId,
    keep: KeepFlags,
    max_entry_bytes: u64,
    range: OplogRange,
    limit_bytes: usize,
    document_bytes: impl Fn(&OplogExportReport) -> anyhow::Result<usize>,
) -> anyhow::Result<OplogExportReport> {
    ctx.silence_app_context_init().await;
    let agent_handler = ctx.agent_handler();
    let agent_id_match = agent_handler.match_agent_id(agent_id).await?;
    let (component, agent_id) = agent_handler
        .component_by_agent_id_match(&agent_id_match)
        .await?;
    let options = OplogExportOptions {
        keep,
        max_entry_bytes,
        from: None,
        query: None,
        page_size: ctx.http_batch_size(),
        cli_version: crate::version().to_string(),
        generated_at: Timestamp::now().to_string(),
    };
    let reads = RestOplogReads {
        ctx: ctx.clone(),
        environment_id: component.environment_id,
        agent_id,
    };
    export_oplog_range(
        reads,
        ExportMode::Tokens(TokenKey::process()),
        options,
        range,
        limit_bytes,
        document_bytes,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::read_failed;
    use crate::error::service::{ServiceError, ServiceErrorKind, ServiceErrorResponse};
    use crate::oplog_export::export::ReadError;
    use test_r::test;

    #[test]
    fn read_failed_keeps_only_the_status() {
        let error = ServiceError {
            service_name: "Worker",
            kind: ServiceErrorKind::ErrorResponse(ServiceErrorResponse {
                status_code: 400,
                errors: vec!["agent env-1/comp-1/Probe(\"MARKER-7\") does not exist".to_string()],
                code: Some("MARKER-7".to_string()),
                additional_fields: Default::default(),
            }),
        };
        let error = read_failed(anyhow::Error::from(error).context("reading MARKER-7"));
        assert!(matches!(error, ReadError::Other(_)));
        assert_eq!(
            format!("{:#}", anyhow::Error::from(error)),
            "A read of the agent failed with HTTP status 400"
        );
        assert_eq!(
            format!(
                "{:#}",
                anyhow::Error::from(read_failed(anyhow::anyhow!("MARKER-7")))
            ),
            "A read of the agent failed before the server answered"
        );
    }

    #[test]
    fn a_refused_or_missing_agent_is_unavailable() {
        for status in [403, 404] {
            let error = ServiceError {
                service_name: "Worker",
                kind: ServiceErrorKind::ErrorResponse(ServiceErrorResponse {
                    status_code: status,
                    errors: vec!["MARKER-7".to_string()],
                    code: None,
                    additional_fields: Default::default(),
                }),
            };
            let error = read_failed(error);
            assert!(matches!(error, ReadError::Unavailable { status: s } if s == status));
            assert_eq!(
                format!("{:#}", anyhow::Error::from(error)),
                format!("A read of the agent failed with HTTP status {status}")
            );
        }
    }
}
