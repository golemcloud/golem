// Copyright 2026 Golem Cloud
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
use crate::tui::ops::agents::AgentModeFilter;
use std::fs;
use std::path::Path;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SessionState {
    context: (String, String, String, String, PathBuf),
    workspace: Workspace,
    dev_primary: DevView,
    dev_focus: DevView,
    destination: OpsDestination,
    routes: Vec<OpsRoute>,
    agent_query: String,
    agent_query_scope: AgentQueryScope,
    agent_dataset_scope: AgentDatasetScope,
    agent_mode: AgentModeFilter,
    agent_selected: usize,
    oplog_query: String,
    oplog_applied_query: oplog::OplogQuery,
    oplog_loaded_filter: String,
    oplog_input_kind: OplogInputKind,
    oplog_representation: OplogRepresentation,
    oplog_order: OplogOrder,
    preferences: TuiPreferences,
}

impl SessionState {
    fn context(app: &TuiApp) -> (String, String, String, String, PathBuf) {
        let context = &app.selected_target.context;
        (
            context.application.clone(),
            context.environment.clone(),
            context.server.clone(),
            context.config_dir.clone(),
            std::env::current_dir().unwrap_or_default(),
        )
    }

    fn capture(app: &TuiApp) -> Self {
        Self {
            context: Self::context(app),
            workspace: app.active_workspace,
            dev_primary: app.dev_primary,
            dev_focus: app.dev_focus,
            destination: app.ops.active_destination(),
            routes: OpsDestination::ALL
                .into_iter()
                .filter_map(|destination| app.ops.route_stack(destination).last().cloned())
                .map(|route| match route {
                    OpsRoute::Ssh(agent) => OpsRoute::Agent(agent),
                    route => route,
                })
                .collect(),
            agent_query: app.ops.agents.query.clone(),
            agent_query_scope: app.ops.agents.query_scope,
            agent_dataset_scope: app.ops.agents.dataset_scope.clone(),
            agent_mode: app.ops.agents.mode,
            agent_selected: app.ops.agents.selected,
            oplog_query: app.ops.oplog.query.clone(),
            oplog_applied_query: app.ops.oplog.applied_query.clone(),
            oplog_loaded_filter: app.ops.oplog.loaded_filter.clone(),
            oplog_input_kind: app.ops.oplog.input_kind,
            oplog_representation: app.ops.oplog.representation,
            oplog_order: app.ops.oplog.order,
            preferences: TuiPreferences::from_state(&app.layout, &app.ops.agents.table),
        }
    }

    fn restore(self, app: &mut TuiApp) {
        if self.context != Self::context(app) {
            return;
        }
        for route in self.routes {
            match route {
                OpsRoute::Root | OpsRoute::Ssh(_) => {}
                OpsRoute::OverviewIssues => app.ops.open_overview_issues(),
                OpsRoute::Agent(agent) => app.ops.open_agent(agent),
                OpsRoute::Oplog(route) => app.ops.open_oplog(route),
                OpsRoute::Stream(agent) => app.ops.open_stream(agent),
                OpsRoute::MetricsPanel(panel) => app.ops.open_metrics_panel(panel),
                OpsRoute::DeploymentHistory => app.ops.open_deployment_history(),
                OpsRoute::DeploymentRevision(revision) => {
                    app.ops.open_deployment_revision(revision)
                }
                OpsRoute::DeploymentCompare(route) => {
                    app.ops
                        .open_deployment_compare(route.base_revision, route.target_revision);
                    if let Some(current) = app.ops.deployment_compare_mut() {
                        current.focus = route.focus;
                    }
                }
            }
        }
        app.active_workspace = self.workspace;
        app.dev_primary = self.dev_primary;
        app.dev_focus = self.dev_focus;
        app.ops.select_destination(self.destination);
        app.ops.agents.query = self.agent_query;
        app.ops.agents.query_scope = self.agent_query_scope;
        app.ops.agents.dataset_scope = self.agent_dataset_scope;
        app.ops.agents.mode = self.agent_mode;
        app.ops.agents.selected = self.agent_selected;
        app.ops.oplog.query = self.oplog_query;
        app.ops.oplog.applied_query = self.oplog_applied_query;
        app.ops.oplog.loaded_filter = self.oplog_loaded_filter;
        app.ops.oplog.input_kind = self.oplog_input_kind;
        app.ops.oplog.representation = self.oplog_representation;
        app.ops.oplog.order = self.oplog_order;
        self.preferences
            .apply(&mut app.layout, &mut app.ops.agents.table);
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SessionSnapshot {
    process_id: u32,
    can_reload: bool,
    reload_error: Option<String>,
    view: SessionState,
}

pub(super) struct SessionFile {
    path: PathBuf,
    last_written: Vec<u8>,
    reload_error: Option<String>,
}

impl SessionFile {
    pub(super) fn from_environment(app: &mut TuiApp) -> anyhow::Result<Option<Self>> {
        std::env::var_os("GOLEM_TUI_SESSION_FILE")
            .map(|path| Self::open(PathBuf::from(path), app))
            .transpose()
    }

    pub(super) fn open(path: PathBuf, app: &mut TuiApp) -> anyhow::Result<Self> {
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<SessionSnapshot>(&bytes)?
                .view
                .restore(app),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(Self {
            path,
            last_written: Vec::new(),
            reload_error: None,
        })
    }

    pub(super) fn update(&mut self, app: &TuiApp) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec(&SessionSnapshot {
            process_id: std::process::id(),
            can_reload: Self::can_reload(app),
            reload_error: self.reload_error.clone(),
            view: SessionState::capture(app),
        })?;
        if bytes != self.last_written {
            let temporary = self.path.with_extension("tmp");
            let mut options = fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.open(&temporary)?.write_all(&bytes)?;
            fs::rename(temporary, &self.path)?;
            self.last_written = bytes;
        }
        Ok(())
    }

    pub(super) fn request_path(path: &Path) -> PathBuf {
        path.with_extension("reload")
    }

    pub(super) fn take_reload_request(&mut self, app: &TuiApp) -> anyhow::Result<bool> {
        match fs::remove_file(Self::request_path(&self.path)) {
            Ok(()) if Self::can_reload(app) => {
                self.reload_error = None;
                Ok(true)
            }
            Ok(()) => {
                self.reload_error = Some(
                    "Finish the active input, command, server, REPL or SSH session before reloading"
                        .to_string(),
                );
                self.update(app)?;
                Ok(false)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn can_reload(app: &TuiApp) -> bool {
        app.mode.current() == InteractionMode::Normal
            && !app.context_switch_pending()
            && !app.command_is_running()
            && matches!(
                app.server.run.status,
                ServerStatus::Stopped | ServerStatus::Failed
            )
            && app.server.run.runtime.is_none()
            && matches!(
                app.repl.run.status,
                ReplStatus::Stopped | ReplStatus::Failed
            )
            && app.repl.run.runtime.is_none()
            && matches!(
                app.ops.ssh.status,
                SshStatus::Disconnected | SshStatus::Failed
            )
            && app.ops.ssh.session.is_none()
            && app.auth_prompt.is_none()
    }
}
