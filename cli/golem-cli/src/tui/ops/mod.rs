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

pub(super) mod agents;
pub(super) mod configuration;
pub(super) mod deployments;
pub(super) mod event;
pub(super) mod metrics;
pub(super) mod oplog;
pub(super) mod overview;
pub(super) mod ssh;
pub(super) mod stream;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) enum OpsDestination {
    Overview,
    Agents,
    Oplog,
    Stream,
    Metrics,
    Deployments,
    Configuration,
}

impl OpsDestination {
    pub(super) const ALL: [Self; 7] = [
        Self::Overview,
        Self::Agents,
        Self::Oplog,
        Self::Stream,
        Self::Metrics,
        Self::Deployments,
        Self::Configuration,
    ];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Agents => "Agents",
            Self::Oplog => "Oplog",
            Self::Stream => "Stream",
            Self::Metrics => "Metrics",
            Self::Deployments => "Deployments",
            Self::Configuration => "Configuration",
        }
    }

    pub(super) fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|destination| *destination == self)
            .unwrap_or_default()
    }

    pub(super) fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub(super) fn previous(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct AgentIdentity {
    pub(super) component: String,
    pub(super) agent_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct OplogRoute {
    pub(super) agents: Vec<AgentIdentity>,
    pub(super) focus: Option<OplogEntryIdentity>,
    pub(super) from_unix_nanos: Option<i64>,
    pub(super) to_unix_nanos: Option<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct OplogEntryIdentity {
    pub(super) agent: AgentIdentity,
    pub(super) index: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) enum DeploymentCompareFocus {
    Base,
    Target,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct DeploymentCompareRoute {
    pub(super) base_revision: u64,
    pub(super) target_revision: u64,
    pub(super) focus: DeploymentCompareFocus,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) enum OpsRoute {
    Root,
    OverviewIssues,
    Agent(AgentIdentity),
    Ssh(AgentIdentity),
    Oplog(OplogRoute),
    Stream(AgentIdentity),
    MetricsPanel(String),
    DeploymentHistory,
    DeploymentRevision(u64),
    DeploymentCompare(DeploymentCompareRoute),
}

pub(super) struct OpsWorkspace {
    active_destination: OpsDestination,
    tab_offset: std::cell::Cell<usize>,
    routes: [Vec<OpsRoute>; OpsDestination::ALL.len()],
    pub(in crate::tui) agents: agents::AgentsState,
    pub(in crate::tui) environment: EnvironmentSummaryState,
    pub(in crate::tui) overview: overview::OverviewState,
    pub(in crate::tui) deployments: deployments::DeploymentsState,
    pub(in crate::tui) metrics: metrics::MetricsState,
    pub(in crate::tui) oplog: oplog::OplogState,
    pub(in crate::tui) configuration: configuration::ConfigurationState,
    pub(in crate::tui) stream: stream::StreamState,
    pub(in crate::tui) ssh: ssh::SshState,
}

impl Default for OpsWorkspace {
    fn default() -> Self {
        Self {
            active_destination: OpsDestination::Overview,
            tab_offset: std::cell::Cell::new(0),
            routes: std::array::from_fn(|_| vec![OpsRoute::Root]),
            agents: agents::AgentsState::default(),
            environment: EnvironmentSummaryState::default(),
            overview: overview::OverviewState::default(),
            deployments: deployments::DeploymentsState::default(),
            metrics: metrics::MetricsState::default(),
            oplog: oplog::OplogState::default(),
            configuration: configuration::ConfigurationState::default(),
            stream: stream::StreamState::default(),
            ssh: ssh::SshState::default(),
        }
    }
}

#[derive(Default)]
pub(in crate::tui) struct EnvironmentSummaryState {
    pub(in crate::tui) generation: u64,
    pub(in crate::tui) context_id: Option<crate::tui::context_executor::TuiContextId>,
    pub(in crate::tui) loading: bool,
    pub(in crate::tui) snapshot: Option<event::OpsEnvironmentSnapshot>,
    pub(in crate::tui) error: Option<String>,
}

impl OpsWorkspace {
    pub(super) fn active_destination(&self) -> OpsDestination {
        self.active_destination
    }

    pub(super) fn select_destination(&mut self, destination: OpsDestination) {
        self.active_destination = destination;
    }

    pub(super) fn tab_offset(&self) -> usize {
        self.tab_offset.get()
    }

    pub(super) fn set_tab_offset(&self, offset: usize) {
        self.tab_offset
            .set(offset.min(OpsDestination::ALL.len().saturating_sub(1)));
    }

    pub(super) fn select_next(&mut self) -> OpsDestination {
        self.active_destination = self.active_destination.next();
        self.active_destination
    }

    pub(super) fn select_previous(&mut self) -> OpsDestination {
        self.active_destination = self.active_destination.previous();
        self.active_destination
    }

    pub(super) fn route_stack(&self, destination: OpsDestination) -> &[OpsRoute] {
        &self.routes[destination.index()]
    }

    pub(super) fn current_route(&self) -> &OpsRoute {
        self.route_stack(self.active_destination)
            .last()
            .unwrap_or(&OpsRoute::Root)
    }

    pub(super) fn overview_page(&self) -> overview::OverviewPage {
        match self.current_route() {
            OpsRoute::OverviewIssues => overview::OverviewPage::Issues,
            _ => overview::OverviewPage::Cockpit,
        }
    }

    pub(super) fn handle_overview_input(
        &mut self,
        input: overview::OverviewInput,
        issues: &[overview::OverviewIssue],
    ) -> overview::OverviewInputResult {
        use overview::{OverviewInput, OverviewInputResult, OverviewItem};

        if self.active_destination != OpsDestination::Overview {
            return OverviewInputResult::Ignored;
        }
        match (self.current_route().clone(), input) {
            (OpsRoute::Root, OverviewInput::Previous) => {
                self.overview.move_item(false);
                OverviewInputResult::Handled
            }
            (OpsRoute::Root, OverviewInput::Next) => {
                self.overview.move_item(true);
                OverviewInputResult::Handled
            }
            (OpsRoute::Root, OverviewInput::SelectItem(index)) => {
                self.overview.selected_item = index.min(OverviewItem::ALL.len() - 1);
                self.open_selected_overview_item(issues)
            }
            (OpsRoute::Root, OverviewInput::Open) => self.open_selected_overview_item(issues),
            (OpsRoute::OverviewIssues, OverviewInput::Previous) => {
                self.overview.move_issue(false, issues.len());
                OverviewInputResult::Handled
            }
            (OpsRoute::OverviewIssues, OverviewInput::Next) => {
                self.overview.move_issue(true, issues.len());
                OverviewInputResult::Handled
            }
            (OpsRoute::OverviewIssues, OverviewInput::SelectIssue(index)) => {
                self.overview.selected_issue = index.min(issues.len().saturating_sub(1));
                self.open_selected_overview_issue(issues)
            }
            (OpsRoute::OverviewIssues, OverviewInput::Open) => {
                self.open_selected_overview_issue(issues)
            }
            _ => OverviewInputResult::Ignored,
        }
    }

    fn open_selected_overview_item(
        &mut self,
        issues: &[overview::OverviewIssue],
    ) -> overview::OverviewInputResult {
        use overview::{OverviewAction, OverviewInputResult, OverviewItem};

        let item = self.overview.selected_item();
        if item != OverviewItem::Issues {
            return OverviewInputResult::Action(OverviewAction::OpenItem(item));
        }
        if issues.is_empty() {
            return OverviewInputResult::Handled;
        }
        self.overview.selected_issue = self
            .overview
            .selected_issue
            .min(issues.len().saturating_sub(1));
        self.open_overview_issues();
        OverviewInputResult::Handled
    }

    fn open_selected_overview_issue(
        &self,
        issues: &[overview::OverviewIssue],
    ) -> overview::OverviewInputResult {
        issues
            .get(self.overview.selected_issue)
            .map(|issue| {
                overview::OverviewInputResult::Action(overview::OverviewAction::OpenIssue(
                    issue.target,
                ))
            })
            .unwrap_or(overview::OverviewInputResult::Handled)
    }

    pub(super) fn current_agent(&self) -> Option<&AgentIdentity> {
        match self.current_route() {
            OpsRoute::Agent(agent) | OpsRoute::Ssh(agent) => Some(agent),
            _ => None,
        }
    }

    pub(super) fn current_oplog(&self) -> Option<&OplogRoute> {
        match self.current_route() {
            OpsRoute::Oplog(route) => Some(route),
            _ => None,
        }
    }

    pub(super) fn current_stream(&self) -> Option<&AgentIdentity> {
        match self.current_route() {
            OpsRoute::Stream(agent) => Some(agent),
            _ => None,
        }
    }

    pub(super) fn clear_oplog_focus(&mut self) {
        if let Some(OpsRoute::Oplog(route)) = self.routes[OpsDestination::Oplog.index()].last_mut()
        {
            route.focus = None;
        }
    }

    pub(super) fn open_agent(&mut self, agent: AgentIdentity) {
        self.active_destination = OpsDestination::Agents;
        self.routes[OpsDestination::Agents.index()].push(OpsRoute::Agent(agent));
    }

    pub(super) fn open_ssh(&mut self, agent: AgentIdentity) {
        self.active_destination = OpsDestination::Agents;
        let routes = &mut self.routes[OpsDestination::Agents.index()];
        if matches!(routes.last(), Some(OpsRoute::Ssh(current)) if current == &agent) {
            return;
        }
        if !matches!(routes.last(), Some(OpsRoute::Agent(current)) if current == &agent) {
            routes.push(OpsRoute::Agent(agent.clone()));
        }
        routes.push(OpsRoute::Ssh(agent));
    }

    pub(super) fn open_overview_issues(&mut self) {
        self.active_destination = OpsDestination::Overview;
        let routes = &mut self.routes[OpsDestination::Overview.index()];
        if !matches!(routes.last(), Some(OpsRoute::OverviewIssues)) {
            routes.push(OpsRoute::OverviewIssues);
        }
    }

    pub(super) fn open_metrics_panel(&mut self, panel_id: String) {
        self.active_destination = OpsDestination::Metrics;
        self.routes[OpsDestination::Metrics.index()].push(OpsRoute::MetricsPanel(panel_id));
    }

    pub(super) fn open_oplog(&mut self, route: OplogRoute) {
        self.active_destination = OpsDestination::Oplog;
        self.routes[OpsDestination::Oplog.index()].push(OpsRoute::Oplog(route));
    }

    pub(super) fn open_stream(&mut self, agent: AgentIdentity) {
        self.active_destination = OpsDestination::Stream;
        let routes = &mut self.routes[OpsDestination::Stream.index()];
        if let Some(OpsRoute::Stream(current)) = routes.last_mut() {
            *current = agent;
        } else {
            routes.push(OpsRoute::Stream(agent));
        }
    }

    pub(super) fn open_deployment_history(&mut self) {
        self.active_destination = OpsDestination::Deployments;
        let routes = &mut self.routes[OpsDestination::Deployments.index()];
        if !matches!(routes.last(), Some(OpsRoute::DeploymentHistory)) {
            routes.push(OpsRoute::DeploymentHistory);
        }
    }

    pub(super) fn open_deployment_revision(&mut self, revision: u64) {
        self.active_destination = OpsDestination::Deployments;
        self.routes[OpsDestination::Deployments.index()]
            .push(OpsRoute::DeploymentRevision(revision));
    }

    pub(super) fn open_deployment_compare(&mut self, base_revision: u64, target_revision: u64) {
        self.active_destination = OpsDestination::Deployments;
        self.routes[OpsDestination::Deployments.index()].push(OpsRoute::DeploymentCompare(
            DeploymentCompareRoute {
                base_revision,
                target_revision,
                focus: DeploymentCompareFocus::Target,
            },
        ));
    }

    pub(super) fn deployment_compare_mut(&mut self) -> Option<&mut DeploymentCompareRoute> {
        match self.routes[OpsDestination::Deployments.index()].last_mut() {
            Some(OpsRoute::DeploymentCompare(route)) => Some(route),
            _ => None,
        }
    }

    pub(super) fn pop_route(&mut self) -> bool {
        let route = &mut self.routes[self.active_destination.index()];
        if route.len() <= 1 {
            return false;
        }
        route.pop();
        true
    }

    pub(super) fn truncate_route(&mut self, destination: OpsDestination, depth: usize) -> bool {
        let route = &mut self.routes[destination.index()];
        let target_len = depth.saturating_add(1).min(route.len());
        if target_len == route.len() {
            self.active_destination = destination;
            return false;
        }
        route.truncate(target_len.max(1));
        self.active_destination = destination;
        true
    }

    pub(super) fn reset_routes(&mut self) {
        for route in &mut self.routes {
            route.truncate(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use test_r::test;

    #[test]
    fn destination_cycle_is_stable_and_wraps() {
        assert_eq!(
            super::OpsDestination::Overview.previous(),
            super::OpsDestination::Configuration
        );
        assert_eq!(
            super::OpsDestination::Configuration.next(),
            super::OpsDestination::Overview
        );
    }

    #[test]
    fn routes_are_retained_per_destination_and_reset_together() {
        let mut app = super::OpsWorkspace::default();
        app.open_agent(super::AgentIdentity {
            component: "component".to_string(),
            agent_id: "agent".to_string(),
        });
        app.select_destination(super::OpsDestination::Metrics);
        assert_eq!(app.current_route(), &super::OpsRoute::Root);

        app.select_destination(super::OpsDestination::Agents);
        assert!(matches!(app.current_route(), super::OpsRoute::Agent(_)));

        app.open_stream(super::AgentIdentity {
            component: "component".to_string(),
            agent_id: "agent".to_string(),
        });
        assert!(matches!(app.current_route(), super::OpsRoute::Stream(_)));
        app.select_destination(super::OpsDestination::Agents);
        assert!(matches!(app.current_route(), super::OpsRoute::Agent(_)));

        app.open_metrics_panel("invocation-rate".to_string());
        assert_eq!(
            app.current_route(),
            &super::OpsRoute::MetricsPanel("invocation-rate".to_string())
        );
        app.select_destination(super::OpsDestination::Agents);
        assert!(matches!(app.current_route(), super::OpsRoute::Agent(_)));

        let agent = super::AgentIdentity {
            component: "component".to_string(),
            agent_id: "agent".to_string(),
        };
        app.open_oplog(super::OplogRoute {
            agents: vec![agent.clone()],
            focus: Some(super::OplogEntryIdentity { agent, index: 42 }),
            from_unix_nanos: None,
            to_unix_nanos: None,
        });
        assert!(matches!(app.current_route(), super::OpsRoute::Oplog(_)));
        app.select_destination(super::OpsDestination::Metrics);
        assert_eq!(
            app.current_route(),
            &super::OpsRoute::MetricsPanel("invocation-rate".to_string())
        );
        app.reset_routes();
        assert_eq!(app.current_route(), &super::OpsRoute::Root);
    }

    #[test]
    fn deployment_routes_preserve_history_revision_and_directional_compare() {
        let mut app = super::OpsWorkspace::default();
        app.open_deployment_history();
        assert_eq!(app.current_route(), &super::OpsRoute::DeploymentHistory);

        app.open_deployment_revision(8);
        assert_eq!(app.current_route(), &super::OpsRoute::DeploymentRevision(8));

        app.open_deployment_compare(7, 8);
        assert_eq!(
            app.current_route(),
            &super::OpsRoute::DeploymentCompare(super::DeploymentCompareRoute {
                base_revision: 7,
                target_revision: 8,
                focus: super::DeploymentCompareFocus::Target,
            })
        );
        app.deployment_compare_mut().expect("compare route").focus =
            super::DeploymentCompareFocus::Base;
        assert!(matches!(
            app.current_route(),
            super::OpsRoute::DeploymentCompare(route)
                if route.focus == super::DeploymentCompareFocus::Base
        ));

        assert!(app.pop_route());
        assert_eq!(app.current_route(), &super::OpsRoute::DeploymentRevision(8));
        assert!(app.pop_route());
        assert_eq!(app.current_route(), &super::OpsRoute::DeploymentHistory);
    }

    #[test]
    fn overview_issue_route_is_retained_without_adding_destinations() {
        let mut app = super::OpsWorkspace::default();
        app.open_overview_issues();
        assert_eq!(app.current_route(), &super::OpsRoute::OverviewIssues);
        app.select_destination(super::OpsDestination::Agents);
        app.select_destination(super::OpsDestination::Overview);
        assert_eq!(app.current_route(), &super::OpsRoute::OverviewIssues);
    }

    #[test]
    fn overview_input_owns_selection_route_and_action_intent() {
        use super::overview::{
            OverviewAction, OverviewInput, OverviewInputResult, OverviewIssue, OverviewIssueTarget,
            OverviewItem, OverviewPage,
        };

        let mut workspace = super::OpsWorkspace::default();
        let issues = vec![OverviewIssue {
            title: "Collector unavailable".to_string(),
            detail: "Open Metrics for details".to_string(),
            target: OverviewIssueTarget::Metrics,
        }];

        assert_eq!(
            workspace.handle_overview_input(OverviewInput::Next, &issues),
            OverviewInputResult::Handled
        );
        assert_eq!(workspace.overview.selected_item(), OverviewItem::Oplog);
        assert_eq!(
            workspace.handle_overview_input(OverviewInput::SelectItem(6), &issues),
            OverviewInputResult::Handled
        );
        assert_eq!(workspace.overview_page(), OverviewPage::Issues);
        assert_eq!(
            workspace.handle_overview_input(OverviewInput::Open, &issues),
            OverviewInputResult::Action(OverviewAction::OpenIssue(OverviewIssueTarget::Metrics))
        );

        workspace.select_destination(super::OpsDestination::Agents);
        assert_eq!(
            workspace.handle_overview_input(OverviewInput::Open, &issues),
            OverviewInputResult::Ignored
        );
    }

    #[test]
    fn ssh_is_an_agent_route_and_does_not_add_an_ops_destination() {
        let mut app = super::OpsWorkspace::default();
        let agent = super::AgentIdentity {
            component: "component".to_string(),
            agent_id: "Agent(\"long-id\")".to_string(),
        };

        app.open_agent(agent.clone());
        app.open_ssh(agent.clone());

        assert_eq!(super::OpsDestination::ALL.len(), 7);
        assert_eq!(app.active_destination(), super::OpsDestination::Agents);
        assert_eq!(app.current_agent(), Some(&agent));
        assert_eq!(app.current_route(), &super::OpsRoute::Ssh(agent));
        assert!(app.pop_route());
        assert!(matches!(app.current_route(), super::OpsRoute::Agent(_)));
    }

    #[test]
    fn route_depth_navigation_keeps_the_target_ancestor() {
        let mut app = super::OpsWorkspace::default();
        app.open_deployment_history();
        app.open_deployment_revision(8);
        app.open_deployment_compare(7, 8);

        assert!(app.truncate_route(super::OpsDestination::Deployments, 1));
        assert_eq!(app.current_route(), &super::OpsRoute::DeploymentHistory);
        assert!(!app.truncate_route(super::OpsDestination::Deployments, 1));
    }
}
