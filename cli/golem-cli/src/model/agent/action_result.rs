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

//! Lightweight structured result views for commands whose human-readable
//! output is mostly progress text printed during the run.
//!
//! Most views implement `NoTextOutput`: when `--format text` is used
//! (the default), the user has already seen the progress lines on stdout
//! and adding another rendering of the same information would just be
//! noise (the bulk views only add a summary of failures). When
//! `--format json/yaml/toon` is used, the progress text is routed
//! to stderr (see `Context::new`) and these structured payloads are
//! emitted on stdout so that automation can rely on a stable schema.

use crate::model::agent::AgentActionError;
use crate::model::cli_output::StructuredOutput;
use crate::model::masking::Masked;
use crate::model::text_format::*;
use golem_common::model::AgentId;
use golem_common::model::component::{ComponentName, ComponentRevision};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDeleteView {
    pub deleted: bool,
    pub agent_id: AgentId,
}

impl Masked for AgentDeleteView {}

impl MessageWithFields for AgentDeleteView {
    fn message(&self) -> String {
        format!("Deleted agent {}", format_message_highlight(&self.agent_id))
    }

    fn fields(&self) -> Vec<(String, String)> {
        let mut fields = FieldsBuilder::new();
        fields.fmt_field("Agent ID", &self.agent_id, format_main_id);
        fields.build()
    }
}

impl StructuredOutput for AgentDeleteView {
    const KIND: &'static str = "agent.delete";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentFileContentsResult {
    pub saved: bool,
    pub agent_id: AgentId,
    pub path: String,
    pub output_path: PathBuf,
    pub bytes: usize,
    pub source: AgentFileSource,
}

/// Where a read found the file of an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum AgentFileSource {
    /// The live files of the agent.
    Live,
    /// The filesystem snapshot whose record is at this oplog index.
    Snapshot { oplog_index: u64 },
}

impl From<golem_common::model::filesystem::FileReadSource> for AgentFileSource {
    fn from(value: golem_common::model::filesystem::FileReadSource) -> Self {
        match value {
            golem_common::model::filesystem::FileReadSource::Live => Self::Live,
            golem_common::model::filesystem::FileReadSource::Snapshot { index } => Self::Snapshot {
                oplog_index: index.as_u64(),
            },
        }
    }
}

impl NoTextOutput for AgentFileContentsResult {}
impl TextOutput for AgentFileContentsResult {}

impl StructuredOutput for AgentFileContentsResult {
    const KIND: &'static str = "agent.file-contents";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInterruptResult {
    pub interrupted: bool,
    pub agent_id: AgentId,
}

impl NoTextOutput for AgentInterruptResult {}
impl TextOutput for AgentInterruptResult {}

impl StructuredOutput for AgentInterruptResult {
    const KIND: &'static str = "agent.interrupt";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentResumeResult {
    pub resumed: bool,
    pub agent_id: AgentId,
}

impl NoTextOutput for AgentResumeResult {}
impl TextOutput for AgentResumeResult {}

impl StructuredOutput for AgentResumeResult {
    const KIND: &'static str = "agent.resume";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSimulateCrashResult {
    pub simulated: bool,
    pub agent_id: AgentId,
}

impl NoTextOutput for AgentSimulateCrashResult {}
impl TextOutput for AgentSimulateCrashResult {}

impl StructuredOutput for AgentSimulateCrashResult {
    const KIND: &'static str = "agent.simulate-crash";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRevertResult {
    pub reverted: bool,
    pub agent_id: AgentId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_oplog_index: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number_of_invocations: Option<u64>,
}

impl NoTextOutput for AgentRevertResult {}
impl TextOutput for AgentRevertResult {}

impl StructuredOutput for AgentRevertResult {
    const KIND: &'static str = "agent.revert";
}

/// Result of redeploying agents. Redeploying is best-effort: `agents` lists the agents that were
/// redeployed and `errors` the ones that failed, so `redeployed` is only true when there are no
/// errors.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRedeployResult {
    pub redeployed: bool,
    pub agents: Vec<AgentRedeploymentMeta>,
    /// The agents that failed to redeploy, with their errors.
    pub errors: Vec<AgentActionError>,
}

impl TextOutput for AgentRedeployResult {
    /// Successful redeploys are already visible as progress lines; only failures get a summary.
    fn log(&self) {
        if !self.errors.is_empty() {
            logln("");
            logln(format!("Failed to redeploy {} agent(s)", self.errors.len()));
            log_table(agent_errors_table(&self.errors));
        }
    }
}

impl StructuredOutput for AgentRedeployResult {
    const KIND: &'static str = "agent.redeploy";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRedeploymentMeta {
    pub component_name: ComponentName,
    /// The ID of the deleted agent.
    pub agent_id: AgentId,
    /// The ID of the recreated agent: the same ID for a keyed agent, a new ID for an agent
    /// without a key.
    pub recreated_agent_id: AgentId,
    pub from_revision: ComponentRevision,
    pub revision: ComponentRevision,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDeleteAllView {
    /// True when every agent was deleted, i.e. `errors` is empty.
    pub deleted: bool,
    pub agents: Vec<AgentDeletionMeta>,
    /// The agents that failed to delete, with their errors.
    pub errors: Vec<AgentActionError>,
}

impl TextOutput for AgentDeleteAllView {
    fn log(&self) {
        logln(format!("Deleted {} agent(s)", self.agents.len()));

        let mut table =
            new_table_full_condensed(vec![Column::new("Component"), Column::new("Agent ID")]);

        for agent in &self.agents {
            table.add_row(vec![
                agent.component_name.to_string(),
                agent.agent_id.to_string(),
            ]);
        }

        log_table(table);

        if !self.errors.is_empty() {
            logln("");
            logln(format!("Failed to delete {} agent(s)", self.errors.len()));
            log_table(agent_errors_table(&self.errors));
        }
    }
}

fn agent_errors_table(errors: &[AgentActionError]) -> ComfyTable {
    let mut table = new_table_full_condensed(vec![
        Column::new("Component"),
        Column::new("Agent ID"),
        Column::new("Error"),
    ]);
    for error in errors {
        table.add_row(vec![
            error.component_name.to_string(),
            error.agent_id.to_string(),
            error.error.clone(),
        ]);
    }
    table
}

impl StructuredOutput for AgentDeleteAllView {
    const KIND: &'static str = "agent.delete-all";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDeletionMeta {
    pub component_name: ComponentName,
    pub agent_id: AgentId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProcessorToggleResult {
    pub activated: bool,
    pub agent_id: AgentId,
    pub processor: String,
    pub priority: i32,
}

impl NoTextOutput for AgentProcessorToggleResult {}
impl TextOutput for AgentProcessorToggleResult {}

impl StructuredOutput for AgentProcessorToggleResult {
    const KIND: &'static str = "agent.processor-toggle";
}
