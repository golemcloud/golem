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

use super::configuration::ConfigurationRefreshPayload;
use super::deployments::DeploymentsPayload;
use super::metrics::MetricsRefreshPayload;
use super::oplog::OplogRefreshPayload;
use super::overview::OverviewObservability;
use super::stream::StreamMessage;
use crate::command_handler::{
    EmbeddedSshResult, SshCompletionCandidate, SshEditorServices, SshSession,
};
use crate::model::agent::{AgentListPageCursor, AgentsMetadataResponseView};
use crate::tui::context_executor::TuiContextTaskResult;
use golem_common::model::agent::DeployedRegisteredAgentType;

pub(in crate::tui) struct AgentRefreshPayload {
    pub(in crate::tui) agents: AgentsMetadataResponseView,
    pub(in crate::tui) cursor: AgentListPageCursor,
    pub(in crate::tui) agent_types: Option<Result<Vec<DeployedRegisteredAgentType>, String>>,
}

#[derive(Clone, Debug)]
pub(in crate::tui) struct OpsEnvironmentSnapshot {
    pub(in crate::tui) deployment: Option<OpsDeploymentSnapshot>,
}

#[derive(Clone, Debug)]
pub(in crate::tui) struct OpsDeploymentSnapshot {
    pub(in crate::tui) deployment_revision: String,
    pub(in crate::tui) version: String,
    pub(in crate::tui) hash: String,
}

pub(in crate::tui) enum OpsEvent {
    AgentRefreshTick,
    AgentRefreshSpinnerTick {
        generation: u64,
    },
    AgentRefreshFinished {
        generation: u64,
        append: bool,
        result: TuiContextTaskResult<AgentRefreshPayload>,
    },
    EnvironmentRefreshFinished {
        generation: u64,
        result: TuiContextTaskResult<OpsEnvironmentSnapshot>,
    },
    OverviewObservabilityFinished {
        generation: u64,
        result: TuiContextTaskResult<OverviewObservability>,
    },
    DeploymentsRefreshFinished {
        generation: u64,
        result: TuiContextTaskResult<DeploymentsPayload>,
    },
    MetricsRefreshTick,
    MetricsRefreshFinished {
        generation: u64,
        result: TuiContextTaskResult<MetricsRefreshPayload>,
    },
    OplogRefreshFinished {
        generation: u64,
        result: TuiContextTaskResult<OplogRefreshPayload>,
    },
    ConfigurationRefreshFinished {
        generation: u64,
        result: TuiContextTaskResult<ConfigurationRefreshPayload>,
    },
    StreamMessage {
        generation: u64,
        message: StreamMessage,
    },
    StreamSessionFinished {
        generation: u64,
        result: TuiContextTaskResult<()>,
    },
    SshConnected {
        generation: u64,
        result: TuiContextTaskResult<(SshSession, SshEditorServices)>,
    },
    SshCompletionFinished {
        generation: u64,
        line: String,
        cursor: usize,
        candidates: Vec<SshCompletionCandidate>,
    },
    SshCommandFinished {
        generation: u64,
        result: TuiContextTaskResult<(SshSession, EmbeddedSshResult)>,
    },
}
