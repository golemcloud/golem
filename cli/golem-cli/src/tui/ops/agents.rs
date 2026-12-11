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

use super::AgentIdentity;
use crate::model::agent::{
    AgentListCursor, AgentListMode, AgentMetadataView, AgentsMetadataResponseView,
};
use crate::tui::context_executor::TuiContextId;
use crate::tui::widgets::{
    CellPolicy, CellTone, ColumnChooserState, CursorCollectionState, PaneTableColumn,
    PaneTableState,
};
use golem_common::model::AgentStatus;
use golem_common::model::oplog::OplogErrorKind;
use ratatui::layout::Alignment;
use serde_json::Value;
use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub(in crate::tui) const AGENT_PAGE_SIZE: u64 = 200;

pub(in crate::tui) const AGENT_COLUMNS: [PaneTableColumn<'static>; 8] = [
    PaneTableColumn {
        id: "agent_id",
        title: "AgentID",
        minimum_width: 18,
        width: 32,
        alignment: Alignment::Left,
        required: true,
        default_visible: true,
        policy: CellPolicy::Ellipsis,
    },
    PaneTableColumn {
        id: "key",
        title: "Key",
        minimum_width: 12,
        width: 32,
        alignment: Alignment::Left,
        required: false,
        default_visible: true,
        policy: CellPolicy::Ellipsis,
    },
    PaneTableColumn {
        id: "status",
        title: "Status",
        minimum_width: 8,
        width: 14,
        alignment: Alignment::Left,
        required: true,
        default_visible: true,
        policy: CellPolicy::Ellipsis,
    },
    PaneTableColumn {
        id: "type",
        title: "Type",
        minimum_width: 10,
        width: 22,
        alignment: Alignment::Left,
        required: false,
        default_visible: true,
        policy: CellPolicy::Ellipsis,
    },
    PaneTableColumn {
        id: "component",
        title: "Component",
        minimum_width: 12,
        width: 28,
        alignment: Alignment::Left,
        required: false,
        default_visible: true,
        policy: CellPolicy::Ellipsis,
    },
    PaneTableColumn {
        id: "revision",
        title: "Revision",
        minimum_width: 8,
        width: 10,
        alignment: Alignment::Right,
        required: false,
        default_visible: false,
        policy: CellPolicy::Ellipsis,
    },
    PaneTableColumn {
        id: "pending",
        title: "Pending",
        minimum_width: 7,
        width: 10,
        alignment: Alignment::Right,
        required: false,
        default_visible: false,
        policy: CellPolicy::Ellipsis,
    },
    PaneTableColumn {
        id: "created_at",
        title: "Created at",
        minimum_width: 12,
        width: 24,
        alignment: Alignment::Left,
        required: false,
        default_visible: false,
        policy: CellPolicy::Ellipsis,
    },
];

pub(in crate::tui) struct AgentsState {
    pub(in crate::tui) mode: AgentModeFilter,
    pub(in crate::tui) query: String,
    pub(in crate::tui) query_scope: AgentQueryScope,
    pub(in crate::tui) dataset_scope: AgentDatasetScope,
    pub(in crate::tui) dataset_filter: Option<AgentDatasetFilterState>,
    pub(in crate::tui) selected: usize,
    pub(in crate::tui) table: PaneTableState,
    pub(in crate::tui) included: HashSet<AgentIdentity>,
    pub(in crate::tui) column_chooser: Option<ColumnChooserState>,
    pub(in crate::tui) detail_visible: bool,
    pub(in crate::tui) focus: AgentOverviewFocus,
    pub(in crate::tui) details_scroll: usize,
    pub(in crate::tui) details_content_height: Cell<usize>,
    pub(in crate::tui) details_viewport_height: Cell<usize>,
    pub(in crate::tui) table_viewport_width: Cell<u16>,
    pub(in crate::tui) table_viewport_height: Cell<u16>,
    pub(in crate::tui) table_first_visible_row: Cell<usize>,
    pub(in crate::tui) table_virtual_width: Cell<u16>,
    pub(in crate::tui) auto_refresh: bool,
    pub(in crate::tui) refresh_running: bool,
    pub(in crate::tui) refresh_generation: u64,
    pub(in crate::tui) refresh_context_id: Option<TuiContextId>,
    pub(in crate::tui) refresh_context_label: Option<String>,
    pub(in crate::tui) refresh_spinner_frame: usize,
    pub(in crate::tui) refresh_spinner_stop: Option<Arc<AtomicBool>>,
    pub(in crate::tui) auto_refresh_stop: Option<Arc<AtomicBool>>,
    pub(in crate::tui) last_error: Option<String>,
    pub(in crate::tui) metadata_error: Option<String>,
    pub(in crate::tui) paging: CursorCollectionState<AgentListCursor>,
    pub(in crate::tui) refresh_append: bool,
    pub(in crate::tui) agents: Vec<AgentListItem>,
    pub(in crate::tui) agent_types: BTreeMap<(String, String), Value>,
}

impl Default for AgentsState {
    fn default() -> Self {
        Self {
            mode: AgentModeFilter::Durable,
            query: String::new(),
            query_scope: AgentQueryScope::AgentId,
            dataset_scope: AgentDatasetScope::All,
            dataset_filter: None,
            selected: 0,
            table: PaneTableState::new(&AGENT_COLUMNS, 0),
            included: HashSet::new(),
            column_chooser: None,
            detail_visible: true,
            focus: AgentOverviewFocus::List,
            details_scroll: 0,
            details_content_height: Cell::new(0),
            details_viewport_height: Cell::new(0),
            table_viewport_width: Cell::new(0),
            table_viewport_height: Cell::new(0),
            table_first_visible_row: Cell::new(0),
            table_virtual_width: Cell::new(0),
            auto_refresh: false,
            refresh_running: false,
            refresh_generation: 0,
            refresh_context_id: None,
            refresh_context_label: None,
            refresh_spinner_frame: 0,
            refresh_spinner_stop: None,
            auto_refresh_stop: None,
            last_error: None,
            metadata_error: None,
            paging: CursorCollectionState::new(AGENT_PAGE_SIZE),
            refresh_append: false,
            agents: Vec::new(),
            agent_types: BTreeMap::new(),
        }
    }
}

impl AgentsState {
    pub(in crate::tui) fn filtered_agents(&self) -> Vec<&AgentListItem> {
        let query = self.query.trim();
        if query.is_empty() {
            return self.agents.iter().collect();
        }

        let query = query.to_lowercase();
        self.agents
            .iter()
            .filter(|agent| {
                self.query_scope
                    .value(agent)
                    .to_lowercase()
                    .contains(&query)
            })
            .collect()
    }

    pub(in crate::tui) fn clamp_selection(&mut self) {
        let count = self.filtered_agents().len();
        if count == 0 {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(count - 1);
        }
        self.table.selected = self.selected;
        self.reveal_selection(count);
    }

    pub(in crate::tui) fn reset_selection(&mut self) {
        self.selected = 0;
        self.table.selected = 0;
        self.table_first_visible_row.set(0);
        self.details_scroll = 0;
    }

    pub(in crate::tui) fn reveal_selection(&self, count: usize) {
        if count == 0 {
            self.table_first_visible_row.set(0);
            return;
        }
        let capacity = self.table_viewport_height.get().saturating_sub(1).max(1) as usize;
        let mut first = self
            .table_first_visible_row
            .get()
            .min(count.saturating_sub(1));
        if self.selected < first {
            first = self.selected;
        } else if self.selected >= first.saturating_add(capacity) {
            first = self.selected.saturating_add(1).saturating_sub(capacity);
        }
        first = first.min(count.saturating_sub(capacity));
        self.table_first_visible_row.set(first);
    }

    pub(in crate::tui) fn selected_agent<'a>(
        &self,
        filtered: &'a [&'a AgentListItem],
    ) -> Option<&'a AgentListItem> {
        filtered.get(self.selected).copied()
    }

    pub(in crate::tui) fn has_more(&self) -> bool {
        self.paging.has_more()
    }

    pub(in crate::tui) fn dataset_label(&self) -> String {
        self.dataset_scope.label()
    }

    pub(in crate::tui) fn open_dataset_filter(&mut self) {
        self.dataset_filter = Some(AgentDatasetFilterState::new(
            &self.dataset_scope,
            &self.agent_types,
            &self.agents,
        ));
    }

    pub(in crate::tui) fn clamp_details_scroll(&mut self) {
        let max = self
            .details_content_height
            .get()
            .saturating_sub(self.details_viewport_height.get());
        self.details_scroll = self.details_scroll.min(max);
    }

    pub(in crate::tui) fn invalidate_refresh(&mut self) {
        self.stop_refresh_spinner();
        self.refresh_running = false;
        self.refresh_context_id = None;
        self.refresh_generation = self.refresh_generation.saturating_add(1);
    }

    pub(in crate::tui) fn stop_refresh_spinner(&mut self) {
        if let Some(stop) = self.refresh_spinner_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tui) enum AgentOverviewFocus {
    List,
    Details,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::tui) enum AgentQueryScope {
    AgentId,
    Key,
    Component,
    AgentType,
}

impl AgentQueryScope {
    pub(in crate::tui) fn next(self) -> Self {
        match self {
            Self::AgentId => Self::Key,
            Self::Key => Self::Component,
            Self::Component => Self::AgentType,
            Self::AgentType => Self::AgentId,
        }
    }

    pub(in crate::tui) fn label(self) -> &'static str {
        match self {
            Self::AgentId => "AgentID",
            Self::Key => "Key",
            Self::Component => "Component",
            Self::AgentType => "Agent type",
        }
    }

    fn value(self, agent: &AgentListItem) -> &str {
        match self {
            Self::AgentId => &agent.agent_id,
            Self::Key => agent.agent_key.as_deref().unwrap_or(""),
            Self::Component => agent.component.as_deref().unwrap_or(""),
            Self::AgentType => agent.agent_type.as_deref().unwrap_or(""),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(in crate::tui) enum AgentDatasetScope {
    All,
    Component(String),
    AgentType {
        component: String,
        agent_type: String,
    },
}

impl AgentDatasetScope {
    pub(in crate::tui) fn label(&self) -> String {
        match self {
            Self::All => "component:any · type:any".to_string(),
            Self::Component(component) => format!("component:{component} · type:any"),
            Self::AgentType {
                component,
                agent_type,
            } => format!("component:{component} · type:{agent_type}"),
        }
    }

    fn matches_query(&self, query: &str) -> bool {
        match self {
            Self::All => "any".contains(query),
            Self::Component(component) => component.to_lowercase().contains(query),
            Self::AgentType {
                component,
                agent_type,
            } => {
                component.to_lowercase().contains(query)
                    || agent_type.to_lowercase().contains(query)
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(in crate::tui) struct AgentDatasetFilterState {
    pub(in crate::tui) choices: Vec<AgentDatasetScope>,
    pub(in crate::tui) query: String,
    pub(in crate::tui) selected: usize,
}

impl AgentDatasetFilterState {
    fn new(
        current: &AgentDatasetScope,
        agent_types: &BTreeMap<(String, String), Value>,
        agents: &[AgentListItem],
    ) -> Self {
        let mut choices = vec![AgentDatasetScope::All];
        let mut types = agent_types
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        types.extend(agents.iter().filter_map(|agent| {
            agent
                .component
                .as_ref()
                .zip(agent.agent_type.as_ref())
                .map(|(component, agent_type)| (component.clone(), agent_type.clone()))
        }));
        let components = types
            .iter()
            .map(|(component, _)| component.clone())
            .collect::<std::collections::BTreeSet<_>>();
        choices.extend(components.into_iter().map(AgentDatasetScope::Component));
        choices.extend(types.into_iter().map(|(component, agent_type)| {
            AgentDatasetScope::AgentType {
                component,
                agent_type,
            }
        }));
        if !choices.contains(current) {
            choices.push(current.clone());
        }
        let selected = choices
            .iter()
            .position(|choice| choice == current)
            .unwrap_or(0);
        Self {
            choices,
            query: String::new(),
            selected,
        }
    }

    pub(in crate::tui) fn filtered_indices(&self) -> Vec<usize> {
        let query = self.query.trim().to_lowercase();
        self.choices
            .iter()
            .enumerate()
            .filter_map(|(index, choice)| {
                if query.is_empty() || choice.matches_query(&query) {
                    Some(index)
                } else {
                    None
                }
            })
            .collect()
    }

    pub(in crate::tui) fn selected_choice(&self) -> Option<&AgentDatasetScope> {
        let index = self.filtered_indices().get(self.selected).copied()?;
        self.choices.get(index)
    }

    pub(in crate::tui) fn reset_filtered_selection(&mut self) {
        self.selected = 0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::tui) enum AgentModeFilter {
    Durable,
    Ephemeral,
    All,
}

impl AgentModeFilter {
    pub(in crate::tui) fn next(self) -> Self {
        match self {
            Self::Durable => Self::Ephemeral,
            Self::Ephemeral => Self::All,
            Self::All => Self::Durable,
        }
    }

    pub(in crate::tui) fn agent_list_mode(self) -> AgentListMode {
        match self {
            Self::Durable => AgentListMode::Durable,
            Self::Ephemeral => AgentListMode::Ephemeral,
            Self::All => AgentListMode::All,
        }
    }

    pub(in crate::tui) fn label(self) -> &'static str {
        match self {
            Self::Durable => "durable",
            Self::Ephemeral => "ephemeral",
            Self::All => "all",
        }
    }
}

#[derive(Clone, Debug)]
pub(in crate::tui) struct AgentListItem {
    pub(in crate::tui) agent_id: String,
    pub(in crate::tui) agent_key: Option<String>,
    pub(in crate::tui) component: Option<String>,
    pub(in crate::tui) agent_type: Option<String>,
    pub(in crate::tui) revision: String,
    pub(in crate::tui) pending: String,
    pub(in crate::tui) created_at: String,
    pub(in crate::tui) status: AgentStatus,
    pub(in crate::tui) last_error_kind: Option<OplogErrorKind>,
    pub(in crate::tui) raw: Value,
}

impl AgentListItem {
    pub(in crate::tui) fn identity(&self) -> AgentIdentity {
        AgentIdentity {
            component: self.component.clone().unwrap_or_default(),
            agent_id: self.agent_id.clone(),
        }
    }

    pub(in crate::tui) fn status_label(&self) -> String {
        if self.last_error_kind == Some(OplogErrorKind::Recovery) {
            "Unavailable".to_string()
        } else {
            self.status.to_string()
        }
    }

    pub(in crate::tui) fn status_tone(&self) -> CellTone {
        if self.last_error_kind == Some(OplogErrorKind::Recovery) {
            return CellTone::Muted;
        }
        match self.status {
            AgentStatus::Running => CellTone::Success,
            AgentStatus::Idle => CellTone::Info,
            AgentStatus::Suspended | AgentStatus::Retrying => CellTone::Warning,
            AgentStatus::Interrupted | AgentStatus::Failed => CellTone::Error,
            AgentStatus::Exited | AgentStatus::Sandboxed => CellTone::Muted,
        }
    }
}

pub(in crate::tui) fn table_row(agent: &AgentListItem) -> Vec<String> {
    vec![
        agent.agent_id.clone(),
        agent.agent_key.clone().unwrap_or_else(|| "-".to_string()),
        agent.status_label(),
        agent.agent_type.clone().unwrap_or_else(|| "-".to_string()),
        agent.component.clone().unwrap_or_else(|| "-".to_string()),
        agent.revision.clone(),
        agent.pending.clone(),
        agent.created_at.clone(),
    ]
}

pub(in crate::tui) fn items_from_metadata_response(
    response: AgentsMetadataResponseView,
) -> Vec<AgentListItem> {
    response
        .agents
        .into_iter()
        .map(item_from_metadata)
        .collect()
}

pub(in crate::tui) fn item_from_metadata(agent: AgentMetadataView) -> AgentListItem {
    let agent_id = agent.agent_id.to_string();
    let agent_key = agent.agent_key.clone();
    let component = Some(agent.component_name.0.clone());
    let agent_type = agent.agent_type.as_ref().map(|name| name.0.clone());
    let status = agent.status;
    let last_error_kind = agent.last_error_kind;
    let revision = agent.component_revision.to_string();
    let pending = agent.pending_invocation_count.to_string();
    let created_at = agent.created_at.to_string();
    let raw = serde_json::to_value(agent).unwrap_or(Value::Null);

    AgentListItem {
        agent_id,
        agent_key,
        component,
        agent_type,
        revision,
        pending,
        created_at,
        status,
        last_error_kind,
        raw,
    }
}
