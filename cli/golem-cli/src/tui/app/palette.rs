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

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ActionId {
    Plan,
    Build,
    Deploy,
    Clean,
    SelectDevBuildDeploy,
    SelectDevServer,
    SelectDevRepl,
    StartServer,
    StopServer,
    ForceStopServer,
    RestartServer,
    FlipPanePlacement,
    ToggleBuildDeployView,
    ToggleServerView,
    ToggleReplView,
    MoveCurrentDevViewToMain,
    RefreshAgents,
    OpenAgentDatasetFilter,
    OpenAgentColumns,
    IncludeAgentMatches,
    ExcludeAgentMatches,
    LoadMoreAgents,
    ToggleAgentAutoRefresh,
    CycleAgentMode,
    ToggleAgentDetails,
    ToggleAgentStream,
    OpenAgentScopeInOplog,
    OpenAgentScopeInMetrics,
    OpenAgentSsh,
    UseEnvironmentMetricsScope,
    NextOpsDestination,
    PreviousOpsDestination,
    CycleAgentFindScope,
    SelectDev,
    SelectOps,
    SelectOpsOverview,
    SelectOpsAgents,
    SelectOpsOplog,
    SelectOpsStream,
    SelectOpsMetrics,
    SelectOpsDeployments,
    SelectOpsConfiguration,
    StartRepl,
    StopRepl,
    ForceStopRepl,
    RestartRepl,
    OpenPalette,
    OpenContextPicker,
    ShowHelp,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActionCategory {
    GoTo,
    Run,
    View,
    Explore,
    Tui,
}

impl ActionCategory {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::GoTo => "go to",
            Self::Run => "run",
            Self::View => "view",
            Self::Explore => "explore",
            Self::Tui => "tui",
        }
    }

    pub(super) fn order(self) -> u8 {
        match self {
            Self::GoTo => 0,
            Self::Run => 1,
            Self::View => 2,
            Self::Explore => 3,
            Self::Tui => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PalettePlacement {
    Context(Workspace),
    ContextAndGlobal(Workspace),
    Global,
}

impl PalettePlacement {
    pub(super) fn visible_in(self, scope: PaletteScope, workspace: Workspace) -> bool {
        match (scope, self) {
            (PaletteScope::Context, Self::Context(context))
            | (PaletteScope::Context, Self::ContextAndGlobal(context)) => context == workspace,
            (PaletteScope::Context, Self::Global) => false,
            (PaletteScope::All, Self::Context(context)) => context == workspace,
            (PaletteScope::All, Self::ContextAndGlobal(_) | Self::Global) => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActionExecution {
    Internal,
    Direct,
    NestedCli,
    ViewNavigation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActionRisk {
    ReadOnly,
    RoutineWrite,
    Disruptive,
    Destructive,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ActionDefinition {
    pub(super) id: ActionId,
    pub(super) label: &'static str,
    pub(super) description: &'static str,
    pub(super) shortcut: Option<&'static str>,
    pub(super) category: ActionCategory,
    pub(super) palette_placement: PalettePlacement,
    #[allow(dead_code)]
    pub(super) execution_kind: ActionExecution,
    pub(super) palette_visible: bool,
}

impl ActionDefinition {
    #[allow(dead_code)]
    pub(super) fn leader_path(self) -> Option<&'static str> {
        match self.id {
            ActionId::SelectDev | ActionId::SelectOps => Some("ctrl+x w"),
            ActionId::NextOpsDestination
            | ActionId::PreviousOpsDestination
            | ActionId::SelectOpsOverview
            | ActionId::SelectOpsAgents
            | ActionId::SelectOpsOplog
            | ActionId::SelectOpsStream
            | ActionId::SelectOpsMetrics
            | ActionId::SelectOpsDeployments
            | ActionId::SelectOpsConfiguration
            | ActionId::SelectDevBuildDeploy
            | ActionId::SelectDevServer
            | ActionId::SelectDevRepl => Some("ctrl+x v"),
            ActionId::FlipPanePlacement
            | ActionId::ToggleBuildDeployView
            | ActionId::ToggleServerView
            | ActionId::ToggleReplView
            | ActionId::MoveCurrentDevViewToMain => Some("ctrl+x l"),
            ActionId::OpenContextPicker => Some("ctrl+x e"),
            ActionId::OpenPalette | ActionId::ShowHelp | ActionId::Quit => None,
            _ => Some("ctrl+x a"),
        }
    }

    pub(super) fn risk(self) -> ActionRisk {
        match self.id {
            ActionId::Clean => ActionRisk::Destructive,
            ActionId::Deploy
            | ActionId::StopServer
            | ActionId::ForceStopServer
            | ActionId::RestartServer
            | ActionId::StopRepl
            | ActionId::ForceStopRepl => ActionRisk::Disruptive,
            ActionId::Build
            | ActionId::StartServer
            | ActionId::StartRepl
            | ActionId::RestartRepl => ActionRisk::RoutineWrite,
            _ => ActionRisk::ReadOnly,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActionAvailability {
    Available,
    Unavailable(&'static str),
}

impl ActionAvailability {
    pub(super) fn is_unavailable(self) -> bool {
        matches!(self, Self::Unavailable(_))
    }
}

pub(super) const ACTIONS: &[ActionDefinition] = &[
    ActionDefinition {
        id: ActionId::Plan,
        label: "Plan",
        description: "Preview deployment changes",
        shortcut: None,
        category: ActionCategory::Run,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::NestedCli,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::Build,
        label: "Build",
        description: "Build the application",
        shortcut: None,
        category: ActionCategory::Run,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::NestedCli,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::Deploy,
        label: "Deploy",
        description: "Deploy the application environment",
        shortcut: None,
        category: ActionCategory::Run,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::NestedCli,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::Clean,
        label: "Clean",
        description: "Clean application build output",
        shortcut: None,
        category: ActionCategory::Run,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::NestedCli,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::SelectDevBuildDeploy,
        label: "Dev / Build & Deploy",
        description: "Show and focus",
        shortcut: None,
        category: ActionCategory::GoTo,
        palette_placement: PalettePlacement::ContextAndGlobal(Workspace::Dev),
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::SelectDevServer,
        label: "Dev / Server",
        description: "Show and focus",
        shortcut: None,
        category: ActionCategory::GoTo,
        palette_placement: PalettePlacement::ContextAndGlobal(Workspace::Dev),
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::SelectDevRepl,
        label: "Dev / REPL",
        description: "Show and focus",
        shortcut: None,
        category: ActionCategory::GoTo,
        palette_placement: PalettePlacement::ContextAndGlobal(Workspace::Dev),
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::StartServer,
        label: "Start Server",
        description: "Review and start the local server",
        shortcut: None,
        category: ActionCategory::Run,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::NestedCli,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::StopServer,
        label: "Stop Server",
        description: "Request a graceful local-server stop",
        shortcut: None,
        category: ActionCategory::Run,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::ForceStopServer,
        label: "Force Stop Server",
        description: "Kill the local server after its graceful-stop window",
        shortcut: None,
        category: ActionCategory::Run,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::RestartServer,
        label: "Restart Server",
        description: "Review settings and restart the local server",
        shortcut: None,
        category: ActionCategory::Run,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::NestedCli,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::FlipPanePlacement,
        label: "Flip Pane Placement",
        description: "Place secondary panes on the right or bottom",
        shortcut: None,
        category: ActionCategory::View,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::ToggleBuildDeployView,
        label: "Toggle Build & Deploy View",
        description: "Show or hide",
        shortcut: None,
        category: ActionCategory::View,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::ToggleServerView,
        label: "Toggle Server View",
        description: "Show or hide",
        shortcut: None,
        category: ActionCategory::View,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::ToggleReplView,
        label: "Toggle REPL View",
        description: "Show or hide",
        shortcut: None,
        category: ActionCategory::View,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::MoveCurrentDevViewToMain,
        label: "Move Current View to Main",
        description: "Promote without hiding other views",
        shortcut: None,
        category: ActionCategory::View,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::RefreshAgents,
        label: "Refresh Agents",
        description: "Refresh the Ops agent list",
        shortcut: Some("ctrl+r"),
        category: ActionCategory::Explore,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::Direct,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::OpenAgentDatasetFilter,
        label: "Filter Agent Dataset",
        description: "Choose a server-side component or agent-type filter",
        shortcut: Some("ctrl+f"),
        category: ActionCategory::Explore,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::OpenAgentColumns,
        label: "Configure Agent Columns",
        description: "Choose visible Agent collection columns",
        shortcut: None,
        category: ActionCategory::View,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::IncludeAgentMatches,
        label: "Include Loaded Matches",
        description: "Include every loaded agent matching the local find",
        shortcut: Some("ctrl+a"),
        category: ActionCategory::Explore,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::ExcludeAgentMatches,
        label: "Exclude Loaded Matches",
        description: "Exclude every loaded agent matching the local find",
        shortcut: Some("ctrl+n"),
        category: ActionCategory::Explore,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::LoadMoreAgents,
        label: "Load Next 200 Agents",
        description: "Fetch one additional batch of up to 200 agents",
        shortcut: Some("ctrl+l"),
        category: ActionCategory::Explore,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::Direct,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::ToggleAgentAutoRefresh,
        label: "Toggle Agent Auto Refresh",
        description: "Toggle automatic agent refresh",
        shortcut: None,
        category: ActionCategory::Explore,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::CycleAgentMode,
        label: "Cycle Agent Mode",
        description: "Cycle durable, ephemeral, all",
        shortcut: None,
        category: ActionCategory::Explore,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::ToggleAgentDetails,
        label: "Toggle Agent Details",
        description: "Show or hide selected agent details",
        shortcut: None,
        category: ActionCategory::View,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::ToggleAgentStream,
        label: "Connect / Disconnect Agent Stream",
        description: "Use the exact Agent scope and retain events in the background",
        shortcut: Some("ctrl+k"),
        category: ActionCategory::Explore,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::Direct,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::OpenAgentScopeInOplog,
        label: "Open Agent Scope in Oplog",
        description: "Use the selected Agent or included set",
        shortcut: None,
        category: ActionCategory::Explore,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::OpenAgentScopeInMetrics,
        label: "Open Agent Scope in Metrics",
        description: "Use the selected Agent or included set",
        shortcut: None,
        category: ActionCategory::Explore,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::OpenAgentSsh,
        label: "Open Agent SSH",
        description: "Open a native shell for one exact Agent",
        shortcut: None,
        category: ActionCategory::Run,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::Direct,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::UseEnvironmentMetricsScope,
        label: "Use Environment Metrics Scope",
        description: "Clear the retained Agent scope",
        shortcut: None,
        category: ActionCategory::Explore,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::NextOpsDestination,
        label: "Next Ops Destination",
        description: "Open the next Ops destination",
        shortcut: None,
        category: ActionCategory::GoTo,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::PreviousOpsDestination,
        label: "Previous Ops Destination",
        description: "Open the previous Ops destination",
        shortcut: None,
        category: ActionCategory::GoTo,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::CycleAgentFindScope,
        label: "Cycle Agent Find Field",
        description: "Search loaded agents by AgentID, component, or agent type",
        shortcut: None,
        category: ActionCategory::Explore,
        palette_placement: PalettePlacement::Context(Workspace::Ops),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::SelectDev,
        label: "Dev",
        description: "Switch workspace",
        shortcut: None,
        category: ActionCategory::GoTo,
        palette_placement: PalettePlacement::Global,
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::SelectOps,
        label: "Ops",
        description: "Switch workspace",
        shortcut: None,
        category: ActionCategory::GoTo,
        palette_placement: PalettePlacement::Global,
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::SelectOpsOverview,
        label: "Ops / Overview",
        description: "Open status and routing",
        shortcut: None,
        category: ActionCategory::GoTo,
        palette_placement: PalettePlacement::ContextAndGlobal(Workspace::Ops),
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::SelectOpsAgents,
        label: "Ops / Agents",
        description: "Open collection",
        shortcut: None,
        category: ActionCategory::GoTo,
        palette_placement: PalettePlacement::ContextAndGlobal(Workspace::Ops),
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::SelectOpsOplog,
        label: "Ops / Oplog",
        description: "Open durable history",
        shortcut: None,
        category: ActionCategory::GoTo,
        palette_placement: PalettePlacement::ContextAndGlobal(Workspace::Ops),
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::SelectOpsStream,
        label: "Ops / Stream",
        description: "Open live Agent events",
        shortcut: None,
        category: ActionCategory::GoTo,
        palette_placement: PalettePlacement::ContextAndGlobal(Workspace::Ops),
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::SelectOpsMetrics,
        label: "Ops / Metrics",
        description: "Open dashboards and Explore",
        shortcut: None,
        category: ActionCategory::GoTo,
        palette_placement: PalettePlacement::ContextAndGlobal(Workspace::Ops),
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::SelectOpsDeployments,
        label: "Ops / Deployments",
        description: "Open revisions and compare",
        shortcut: None,
        category: ActionCategory::GoTo,
        palette_placement: PalettePlacement::ContextAndGlobal(Workspace::Ops),
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::SelectOpsConfiguration,
        label: "Ops / Configuration",
        description: "Open environment, account, and server configuration",
        shortcut: None,
        category: ActionCategory::GoTo,
        palette_placement: PalettePlacement::ContextAndGlobal(Workspace::Ops),
        execution_kind: ActionExecution::ViewNavigation,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::StartRepl,
        label: "Start REPL",
        description: "Review settings and start the application REPL",
        shortcut: None,
        category: ActionCategory::Run,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::NestedCli,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::StopRepl,
        label: "Stop REPL",
        description: "Request a graceful REPL stop",
        shortcut: None,
        category: ActionCategory::Run,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::ForceStopRepl,
        label: "Force Stop REPL",
        description: "Kill the REPL after its graceful-stop window",
        shortcut: None,
        category: ActionCategory::Run,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::RestartRepl,
        label: "Restart REPL",
        description: "Restart the embedded REPL",
        shortcut: None,
        category: ActionCategory::Run,
        palette_placement: PalettePlacement::Context(Workspace::Dev),
        execution_kind: ActionExecution::NestedCli,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::OpenPalette,
        label: "Open Commands",
        description: "Open the searchable command overlay",
        shortcut: Some("ctrl+p"),
        category: ActionCategory::Tui,
        palette_placement: PalettePlacement::Global,
        execution_kind: ActionExecution::Internal,
        palette_visible: false,
    },
    ActionDefinition {
        id: ActionId::OpenContextPicker,
        label: "Switch Context",
        description: "Switch selected TUI context",
        shortcut: Some("ctrl+x e"),
        category: ActionCategory::GoTo,
        palette_placement: PalettePlacement::Global,
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::ShowHelp,
        label: "Show Help",
        description: "Show TUI shortcuts",
        shortcut: Some("ctrl+h"),
        category: ActionCategory::Tui,
        palette_placement: PalettePlacement::Global,
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
    ActionDefinition {
        id: ActionId::Quit,
        label: "Quit",
        description: "Exit the TUI",
        shortcut: Some("ctrl+q"),
        category: ActionCategory::Tui,
        palette_placement: PalettePlacement::Global,
        execution_kind: ActionExecution::Internal,
        palette_visible: true,
    },
];

pub(super) fn action(id: ActionId) -> &'static ActionDefinition {
    ACTIONS
        .iter()
        .find(|action| action.id == id)
        .expect("registered action")
}

pub(super) fn palette_actions(scope: PaletteScope, app: &TuiApp) -> Vec<ActionDefinition> {
    ACTIONS
        .iter()
        .copied()
        .filter(|action| action.palette_visible)
        .filter(|action| action_visible_for_state(action.id, app))
        .filter(|action| {
            action
                .palette_placement
                .visible_in(scope, app.active_workspace)
        })
        .collect()
}

pub(super) fn action_visible_for_state(id: ActionId, app: &TuiApp) -> bool {
    match id {
        ActionId::RefreshAgents
        | ActionId::OpenAgentDatasetFilter
        | ActionId::OpenAgentColumns
        | ActionId::IncludeAgentMatches
        | ActionId::ExcludeAgentMatches
        | ActionId::LoadMoreAgents
        | ActionId::ToggleAgentAutoRefresh
        | ActionId::CycleAgentMode
        | ActionId::ToggleAgentDetails
        | ActionId::CycleAgentFindScope => app.ops_agents_focused(),
        ActionId::OpenAgentScopeInOplog | ActionId::OpenAgentScopeInMetrics => {
            app.active_workspace == Workspace::Ops
                && app.ops.active_destination() == OpsDestination::Agents
        }
        ActionId::OpenAgentSsh => {
            app.active_workspace == Workspace::Ops
                && app.ops.active_destination() == OpsDestination::Agents
        }
        ActionId::ToggleAgentStream => {
            app.active_workspace == Workspace::Ops
                && matches!(
                    app.ops.active_destination(),
                    OpsDestination::Agents | OpsDestination::Oplog | OpsDestination::Stream
                )
        }
        ActionId::UseEnvironmentMetricsScope => {
            app.active_workspace == Workspace::Ops
                && app.ops.active_destination() == OpsDestination::Metrics
                && app.ops.metrics.source
                    == crate::model::local_observability::LocalMetricSource::Agents
                && !app.ops.metrics.agent_scope.is_empty()
        }
        ActionId::StartServer => matches!(
            app.server.run.status,
            ServerStatus::Stopped | ServerStatus::Failed
        ),
        ActionId::StopServer => matches!(
            app.server.run.status,
            ServerStatus::Starting | ServerStatus::Running
        ),
        ActionId::ForceStopServer => app.server.run.status == ServerStatus::Stopping,
        ActionId::RestartServer => matches!(
            app.server.run.status,
            ServerStatus::Starting | ServerStatus::Running
        ),
        ActionId::StartRepl => matches!(
            app.repl.run.status,
            ReplStatus::Stopped | ReplStatus::Failed
        ),
        ActionId::StopRepl => matches!(
            app.repl.run.status,
            ReplStatus::Starting | ReplStatus::Running
        ),
        ActionId::ForceStopRepl => app.repl.run.status == ReplStatus::Stopping,
        ActionId::RestartRepl => matches!(
            app.repl.run.status,
            ReplStatus::Starting | ReplStatus::Running
        ),
        _ => true,
    }
}

pub(super) const PALETTE_FUZZY_RESULT_LIMIT: usize = 5;
pub(super) const PALETTE_FUZZY_EXTRA_SPAN: usize = 3;

#[derive(Debug, Clone)]
pub(super) struct PaletteMatch {
    pub(super) action: ActionDefinition,
    pub(super) rank: u8,
    pub(super) score: i64,
    pub(super) registry_index: usize,
    pub(super) label_matches: Vec<usize>,
    pub(super) shortcut_matches: Vec<usize>,
    pub(super) description_matches: Vec<usize>,
    pub(super) category_matched: bool,
}

pub(super) fn palette_action_description(app: &TuiApp, action: &ActionDefinition) -> String {
    match app.action_availability(action) {
        ActionAvailability::Available => action.description.to_string(),
        ActionAvailability::Unavailable(reason) => format!("Unavailable — {reason}"),
    }
}

pub(super) fn ranked_palette_actions(
    query: &str,
    scope: PaletteScope,
    app: &TuiApp,
) -> Vec<PaletteMatch> {
    let query = query.trim();
    if query.is_empty() {
        let mut matches = palette_actions(scope, app)
            .into_iter()
            .map(|action| PaletteMatch {
                action,
                rank: 0,
                score: 0,
                registry_index: ACTIONS
                    .iter()
                    .position(|registered| registered.id == action.id)
                    .expect("registered palette action"),
                label_matches: Vec::new(),
                shortcut_matches: Vec::new(),
                description_matches: Vec::new(),
                category_matched: false,
            })
            .collect::<Vec<_>>();
        matches.sort_by_key(|matched| (matched.action.category.order(), matched.registry_index));
        return matches;
    }

    let actions = palette_actions(scope, app);
    let mut matches = actions
        .iter()
        .copied()
        .into_iter()
        .filter_map(|action| {
            let registry_index = ACTIONS
                .iter()
                .position(|registered| registered.id == action.id)
                .expect("registered palette action");
            structured_palette_match(action, query, registry_index, app)
        })
        .collect::<Vec<_>>();

    if matches.is_empty() && query.chars().count() >= 3 {
        matches = fuzzy_palette_matches(&actions, query, app);
    }

    matches.sort_by(|left, right| {
        left.rank
            .cmp(&right.rank)
            .then_with(|| right.score.cmp(&left.score))
            .then_with(|| {
                app.action_availability(&left.action)
                    .is_unavailable()
                    .cmp(&app.action_availability(&right.action).is_unavailable())
            })
            .then_with(|| left.registry_index.cmp(&right.registry_index))
    });
    if matches.first().is_some_and(|matched| matched.rank == 5) {
        matches.truncate(PALETTE_FUZZY_RESULT_LIMIT);
    }
    matches
}

pub(super) fn structured_palette_match(
    action: ActionDefinition,
    query: &str,
    registry_index: usize,
    app: &TuiApp,
) -> Option<PaletteMatch> {
    let query = query.to_ascii_lowercase();
    let label = action.label.to_ascii_lowercase();
    let query_tokens = query.split_whitespace().collect::<Vec<_>>();
    let mut matched = PaletteMatch {
        action,
        rank: 0,
        score: 0,
        registry_index,
        label_matches: Vec::new(),
        shortcut_matches: Vec::new(),
        description_matches: Vec::new(),
        category_matched: false,
    };

    if label == query {
        matched.label_matches = (0..action.label.chars().count()).collect();
        return Some(matched);
    }
    if label.starts_with(&query) {
        matched.rank = 1;
        matched.label_matches = (0..query.chars().count()).collect();
        return Some(matched);
    }
    if let Some(indices) = word_prefix_match_indices(action.label, &query_tokens) {
        matched.rank = 2;
        matched.label_matches = indices;
        return Some(matched);
    }
    if let Some(indices) = substring_match_indices(action.label, &query) {
        matched.rank = 3;
        matched.label_matches = indices;
        return Some(matched);
    }

    let searchable_description = matches!(
        app.action_availability(&action),
        ActionAvailability::Available
    )
    .then_some(action.description);
    for token in query_tokens {
        if let Some(indices) = word_prefix_match_indices(action.label, &[token]) {
            matched.label_matches.extend(indices);
        } else if word_prefix_match_indices(action.category.label(), &[token]).is_some() {
            matched.category_matched = true;
        } else if let Some(indices) = searchable_description
            .and_then(|description| word_prefix_match_indices(description, &[token]))
        {
            matched.description_matches.extend(indices);
        } else if let Some(indices) = action
            .shortcut
            .and_then(|shortcut| substring_match_indices(shortcut, token))
        {
            matched.shortcut_matches.extend(indices);
        } else {
            return None;
        }
    }

    matched.rank = 4;
    normalize_match_indices(&mut matched.label_matches);
    normalize_match_indices(&mut matched.shortcut_matches);
    normalize_match_indices(&mut matched.description_matches);
    Some(matched)
}

pub(super) fn fuzzy_palette_matches(
    actions: &[ActionDefinition],
    query: &str,
    app: &TuiApp,
) -> Vec<PaletteMatch> {
    let matcher = SkimMatcherV2::default();
    let query = query.to_ascii_lowercase();
    let query_length = query.chars().count();
    let mut matches = actions
        .iter()
        .copied()
        .filter_map(|action| {
            let (score, indices) =
                matcher.fuzzy_indices(&action.label.to_ascii_lowercase(), &query)?;
            let span = indices
                .last()
                .zip(indices.first())
                .map(|(last, first)| last.saturating_sub(*first) + 1)
                .unwrap_or_default();
            if span > query_length + PALETTE_FUZZY_EXTRA_SPAN {
                return None;
            }
            Some(PaletteMatch {
                action,
                rank: 5,
                score,
                registry_index: ACTIONS
                    .iter()
                    .position(|registered| registered.id == action.id)
                    .expect("registered palette action"),
                label_matches: indices,
                shortcut_matches: Vec::new(),
                description_matches: Vec::new(),
                category_matched: false,
            })
        })
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| {
                app.action_availability(&left.action)
                    .is_unavailable()
                    .cmp(&app.action_availability(&right.action).is_unavailable())
            })
            .then_with(|| left.registry_index.cmp(&right.registry_index))
    });
    matches.truncate(PALETTE_FUZZY_RESULT_LIMIT);
    matches
}

pub(super) fn substring_match_indices(text: &str, query: &str) -> Option<Vec<usize>> {
    let text = text.to_ascii_lowercase().chars().collect::<Vec<_>>();
    let query = query.to_ascii_lowercase().chars().collect::<Vec<_>>();
    if query.is_empty() || query.len() > text.len() {
        return None;
    }
    let start = text
        .windows(query.len())
        .position(|candidate| candidate == query)?;
    Some((start..start + query.len()).collect())
}

pub(super) fn word_prefix_match_indices(text: &str, query_tokens: &[&str]) -> Option<Vec<usize>> {
    if query_tokens.is_empty() {
        return None;
    }
    let words = indexed_words(text);
    let mut matches = Vec::new();
    for query in query_tokens {
        let query = query.to_ascii_lowercase();
        let (_, indices) = words.iter().find(|(word, _)| word.starts_with(&query))?;
        matches.extend(indices.iter().take(query.chars().count()).copied());
    }
    normalize_match_indices(&mut matches);
    Some(matches)
}

pub(super) fn indexed_words(text: &str) -> Vec<(String, Vec<usize>)> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut indices = Vec::new();
    for (index, character) in text.chars().enumerate() {
        if character.is_alphanumeric() {
            word.extend(character.to_lowercase());
            indices.push(index);
        } else if !word.is_empty() {
            words.push((std::mem::take(&mut word), std::mem::take(&mut indices)));
        }
    }
    if !word.is_empty() {
        words.push((word, indices));
    }
    words
}

pub(super) fn normalize_match_indices(indices: &mut Vec<usize>) {
    indices.sort_unstable();
    indices.dedup();
}

pub(super) fn filtered_actions(
    query: &str,
    scope: PaletteScope,
    app: &TuiApp,
) -> Vec<ActionDefinition> {
    ranked_palette_actions(query, scope, app)
        .into_iter()
        .map(|matched| matched.action)
        .collect()
}
