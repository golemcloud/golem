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

#[cfg(feature = "tui-preview")]
mod preview_fixture;

#[cfg(feature = "tui-preview")]
pub(super) use preview_fixture::render_preview_buffer;
#[cfg(all(feature = "tui-preview", test))]
pub(super) use preview_fixture::render_production_preview_buffer;

use crate::agent_id_display::{
    AgentIdHighlightKind, format_agent_id_for_terminal, highlight_agent_id,
};
use crate::app::context::ApplicationContext;
use crate::auth::AuthPresenter;
use crate::command::GolemCliGlobalFlags;
use crate::command_handler::{
    AgentStreamItem, Handlers, SshCommandHandler, SshCompletionKind, SshEditorServices, SshPaint,
};
use crate::config::Config;
use crate::context::Context;
use crate::log::Output;
use crate::model::agent::oplog::OplogEntryGroupKey;
#[cfg(test)]
use crate::model::agent::{AgentListMode, AgentMetadataView, AgentsMetadataResponseView};
use crate::model::agent::{AgentListPageCursor, AgentListRequest, RawAgentId};
use crate::model::app::ApplicationSourceMode;
use crate::model::app_raw::{BuiltinServer, Server};
use crate::model::environment::{EnvironmentReference, EnvironmentResolveMode};
use crate::model::masking::Masked;
use crate::tui::TuiEvent;
use crate::tui::context_executor::{TuiContextExecutor, TuiContextId, TuiContextTaskResult};
use crate::tui::input::encode_key_for_pty;
use crate::tui::interaction::{InteractionMode, ModeStack};
use crate::tui::layout::{
    self, DragTarget, LayoutInput, RegionKind, ScrollbarTarget, TuiLayoutState, UiGeometry,
    adaptive_data_popup_rect, content_popup_rect,
};
use crate::tui::navigation::{DevView, Workspace};
use crate::tui::nested_cli::{
    CommandExit, NestedCliEvent, NestedCliRuntime, NestedCliSpec, NestedCliTarget, spawn_nested_cli,
};
#[cfg(test)]
use crate::tui::ops::agents::AgentModeFilter;
use crate::tui::ops::agents::{
    self, AGENT_COLUMNS, AGENT_PAGE_SIZE, AgentDatasetScope, AgentListItem, AgentOverviewFocus,
    AgentQueryScope,
};
use crate::tui::ops::configuration::{self, ConfigurationRefreshPayload, ConfigurationScope};
use crate::tui::ops::deployments::{
    self, DeploymentChangeKind, DeploymentExplorerFocus, RECENT_LIMIT,
};
use crate::tui::ops::event::{
    AgentRefreshPayload, OpsDeploymentSnapshot, OpsEnvironmentSnapshot, OpsEvent,
};
use crate::tui::ops::metrics::{
    self, MAX_EXPLORE_SERIES, MetricsFocus, MetricsLoad, MetricsMode, MetricsQuery, MetricsRange,
    MetricsRefreshPayload, MetricsState,
};
use crate::tui::ops::oplog::{
    self, OplogAgent, OplogAgentRequest, OplogFocus, OplogInputKind, OplogLoadPosition, OplogOrder,
    OplogRefreshPayload, OplogRepresentation, OplogState,
};
use crate::tui::ops::overview::{
    self, OverviewAction, OverviewInput, OverviewInputResult, OverviewIssue, OverviewIssueTarget,
    OverviewItem, OverviewObservability, OverviewPage,
};
use crate::tui::ops::ssh::{SshLineKind, SshStatus};
use crate::tui::ops::stream::{self, StreamStatus};
use crate::tui::ops::{
    AgentIdentity, DeploymentCompareFocus, OplogEntryIdentity, OplogRoute, OpsDestination,
    OpsRoute, OpsWorkspace,
};
use crate::tui::terminal::TerminalGuard;
use crate::tui::terminal_screen::TerminalScreen;
use crate::tui::visual::active_style;
use crate::tui::visual::{TuiVisualStyle, with_style};
use crate::tui::widgets::{
    ActionButton, BreadcrumbBar, BreadcrumbItem, CellPolicy, CellTone, CollectionQueryBar,
    ColumnChooserState, CommandMarker, CommandRow, ContextHeader, ContextPair, ControlChoice,
    ControlGroup, ControlStrip, DecisionTableRow, FieldRow, FooterStatusCluster, FooterStatusItem,
    HelpRow, JsonDocument, KeyHint, NavigationRow, Notice, NoticeKind, OverlayFrame, PaneChrome,
    PaneFocus, PaneHeaderStatus, PaneLayout, PaneScrollbarSlot, PaneStatusTone, PaneTable,
    PaneTableCell, PaneTableCellSpan, PaneTableColumn, PaneTableState, RelatedAction,
    RelatedActions, ReviewFieldRow, ScrollableDocument, SearchInput, SectionHeading, SelectableRow,
    ShortcutRow, StatusKind, StatusMarker, WorkspaceItem, WorkspaceSelector, fit,
    pane_table_virtual_width, render_scrollbar, responsive_table_columns, shortcut_line,
    wrap_styled_line,
};
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use futures_util::StreamExt;
use fuzzy_matcher::FuzzyMatcher;
use fuzzy_matcher::skim::SkimMatcherV2;
use golem_client::model::{EnvironmentWithDetails, OAuth2WebflowData};
use golem_common::base_model::tool::ToolName;
#[cfg(test)]
use golem_common::model::AgentStatus;
use golem_common::model::LogLevel;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, ScrollbarState, Wrap};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{Write, stdout};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{
    mpsc::{self, Receiver, Sender},
    oneshot,
};
use tokio::time::{Duration, sleep};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const TUI_EVENT_CHANNEL_CAPACITY: usize = 1024;
const TUI_OUTPUT_CHANNEL_CAPACITY: usize = 64;
const TUI_TERMINAL_CHANNEL_CAPACITY: usize = 128;
const CONTEXT_PICKER_RIGHT_PADDING: usize = 4;
const COMPLETED_JOB_LIMIT: usize = 20;
const FORCE_STOP_DELAY: Duration = Duration::from_secs(5);

fn force_stop_available(requested_at: Option<Instant>) -> bool {
    requested_at.is_some_and(|requested| requested.elapsed() >= FORCE_STOP_DELAY)
}

#[derive(Clone)]
struct TuiEventSender {
    control: Sender<TuiEvent>,
    output: Sender<TuiEvent>,
}

impl TuiEventSender {
    fn new(control: Sender<TuiEvent>, output: Sender<TuiEvent>) -> Self {
        Self { control, output }
    }

    async fn send(
        &self,
        event: TuiEvent,
    ) -> Result<(), tokio::sync::mpsc::error::SendError<TuiEvent>> {
        self.control.send(event).await
    }

    fn try_send(&self, event: TuiEvent) -> Result<(), TrySendError<TuiEvent>> {
        self.control.try_send(event)
    }

    fn control(&self) -> Sender<TuiEvent> {
        self.control.clone()
    }

    fn output(&self) -> Sender<TuiEvent> {
        self.output.clone()
    }

    #[cfg(test)]
    fn single(sender: Sender<TuiEvent>) -> Self {
        Self::new(sender.clone(), sender)
    }
}

pub async fn run(ctx: Arc<Context>, global_flags: GolemCliGlobalFlags) -> anyhow::Result<()> {
    let context_executor = Arc::new(TuiContextExecutor::new(ctx.clone()));
    let mut app = TuiApp::from_launch(TuiLaunchConfig::new(ctx.clone(), global_flags));
    app.context_executor = Some(context_executor);
    let mut terminal = TerminalGuard::enter()?;
    let (control_tx, mut control_rx) = mpsc::channel::<TuiEvent>(TUI_EVENT_CHANNEL_CAPACITY);
    let (output_tx, mut output_rx) = mpsc::channel::<TuiEvent>(TUI_OUTPUT_CHANNEL_CAPACITY);
    let (terminal_tx, mut terminal_rx) = mpsc::channel::<Event>(TUI_TERMINAL_CHANNEL_CAPACITY);
    let event_tx = TuiEventSender::new(control_tx, output_tx);
    spawn_terminal_event_reader(terminal_tx);
    app.refresh_agents(Some(&event_tx));
    spawn_metrics_auto_refresh(event_tx.clone());

    terminal.draw(|frame| render(frame, &app))?;
    app.sync_nested_session_sizes();

    while !app.should_quit {
        let Some(event) = next_tui_event(&mut terminal_rx, &mut control_rx, &mut output_rx).await
        else {
            break;
        };
        match event {
            TuiEvent::AuthPromptStarted { url, ready } => {
                terminal.suspend()?;
                print_tui_auth_prompt(&url)?;
                app.handle_event(
                    TuiEvent::AuthPromptStarted {
                        url,
                        ready: dropped_auth_prompt_ready(),
                    },
                    &event_tx,
                );
                let _ = ready.send(());
            }
            TuiEvent::AuthPromptFinished => {
                app.handle_event(TuiEvent::AuthPromptFinished, &event_tx);
                let redraw = terminal
                    .resume()
                    .and_then(|_| terminal.draw(|frame| render(frame, &app)));
                if let Err(error) = redraw {
                    terminal.restore_for_exit();
                    return Err(error);
                }
                app.sync_nested_session_sizes();
            }
            TuiEvent::Terminal(_)
                if app
                    .auth_prompt
                    .as_ref()
                    .is_some_and(|prompt| !prompt.url.is_empty()) => {}
            event => {
                app.handle_event(event, &event_tx);
                if app.auth_prompt.is_none() {
                    terminal.draw(|frame| render(frame, &app))?;
                    app.sync_nested_session_sizes();
                }
            }
        }
    }

    app.save_preferences();
    app.cleanup_running_command();
    Ok(())
}

async fn next_tui_event(
    terminal_rx: &mut Receiver<Event>,
    control_rx: &mut Receiver<TuiEvent>,
    output_rx: &mut Receiver<TuiEvent>,
) -> Option<TuiEvent> {
    tokio::select! {
        biased;
        event = terminal_rx.recv() => event.map(TuiEvent::Terminal),
        event = control_rx.recv() => event,
        event = output_rx.recv() => event,
    }
}

#[derive(Clone)]
pub(crate) struct TuiLaunchConfig {
    initial_context: Arc<Context>,
    base_flags: GolemCliGlobalFlags,
}

impl TuiLaunchConfig {
    fn new(initial_context: Arc<Context>, base_flags: GolemCliGlobalFlags) -> Self {
        Self {
            initial_context,
            base_flags,
        }
    }
}

fn spawn_terminal_event_reader(event_tx: Sender<Event>) {
    tokio::spawn(async move {
        let mut reader = EventStream::new();
        while let Some(event) = reader.next().await {
            match event {
                Ok(event) => {
                    if event_tx.send(event).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
}

fn spawn_command_spinner(command_id: u64, event_tx: TuiEventSender, stop: Arc<AtomicBool>) {
    tokio::spawn(async move {
        while !stop.load(Ordering::Relaxed) {
            sleep(Duration::from_millis(120)).await;
            if stop.load(Ordering::Relaxed) {
                return;
            }
            if event_channel_closed(event_tx.try_send(TuiEvent::SpinnerTick(command_id))) {
                return;
            }
        }
    });
}

fn spawn_server_spinner(server_id: u64, event_tx: TuiEventSender, stop: Arc<AtomicBool>) {
    tokio::spawn(async move {
        while !stop.load(Ordering::Relaxed) {
            sleep(Duration::from_millis(120)).await;
            if stop.load(Ordering::Relaxed) {
                return;
            }
            if event_channel_closed(event_tx.try_send(TuiEvent::ServerSpinnerTick(server_id))) {
                return;
            }
        }
    });
}

fn spawn_agent_auto_refresh(event_tx: TuiEventSender, stop: Arc<AtomicBool>) {
    tokio::spawn(async move {
        while !stop.load(Ordering::Relaxed) {
            sleep(Duration::from_secs(5)).await;
            if stop.load(Ordering::Relaxed) {
                return;
            }
            if event_channel_closed(event_tx.try_send(TuiEvent::Ops(OpsEvent::AgentRefreshTick))) {
                return;
            }
        }
    });
}

fn spawn_metrics_auto_refresh(event_tx: TuiEventSender) {
    tokio::spawn(async move {
        loop {
            sleep(metrics::REFRESH_INTERVAL).await;
            if event_channel_closed(event_tx.try_send(TuiEvent::Ops(OpsEvent::MetricsRefreshTick)))
            {
                return;
            }
        }
    });
}

fn spawn_agent_refresh_spinner(generation: u64, event_tx: TuiEventSender, stop: Arc<AtomicBool>) {
    tokio::spawn(async move {
        while !stop.load(Ordering::Relaxed) {
            sleep(Duration::from_millis(120)).await;
            if stop.load(Ordering::Relaxed) {
                return;
            }
            if event_channel_closed(event_tx.try_send(TuiEvent::Ops(
                OpsEvent::AgentRefreshSpinnerTick { generation },
            ))) {
                return;
            }
        }
    });
}

fn spawn_context_environment_list_spinner(
    generation: u64,
    event_tx: TuiEventSender,
    stop: Arc<AtomicBool>,
) {
    tokio::spawn(async move {
        while !stop.load(Ordering::Relaxed) {
            sleep(Duration::from_millis(120)).await;
            if stop.load(Ordering::Relaxed) {
                return;
            }
            if event_channel_closed(
                event_tx.try_send(TuiEvent::ContextEnvironmentListTick { generation }),
            ) {
                return;
            }
        }
    });
}

fn event_channel_closed(result: Result<(), TrySendError<TuiEvent>>) -> bool {
    matches!(result, Err(TrySendError::Closed(_)))
}

fn tui_auth_prompt_text(url: &str) -> String {
    format!(
        "\nAuthenticate with GitHub\n\nOpen this URL in a browser:\n{url}\n\nWaiting for authentication...\n"
    )
}

fn print_tui_auth_prompt(url: &str) -> anyhow::Result<()> {
    let mut stdout = stdout();
    stdout.write_all(tui_auth_prompt_text(url).as_bytes())?;
    stdout.flush()?;
    Ok(())
}

fn dropped_auth_prompt_ready() -> oneshot::Sender<()> {
    let (ready, _rx) = oneshot::channel();
    ready
}

struct TuiAuthPresenter {
    event_tx: TuiEventSender,
}

#[async_trait::async_trait]
impl AuthPresenter for TuiAuthPresenter {
    async fn oauth2_started(&self, data: &OAuth2WebflowData) {
        let (ready_tx, ready_rx) = oneshot::channel();
        if self
            .event_tx
            .send(TuiEvent::AuthPromptStarted {
                url: data.url.to_string(),
                ready: ready_tx,
            })
            .await
            .is_ok()
        {
            let _ = ready_rx.await;
        }
    }

    async fn oauth2_finished(&self) {
        let _ = self.event_tx.send(TuiEvent::AuthPromptFinished).await;
    }
}

fn tui_auth_presenter(event_tx: &TuiEventSender) -> Arc<dyn AuthPresenter> {
    Arc::new(TuiAuthPresenter {
        event_tx: event_tx.clone(),
    })
}

enum MetricOplogTarget {
    Exact {
        agent: AgentIdentity,
        index: u64,
    },
    Range {
        agent: AgentIdentity,
        from_unix_nanos: i64,
        to_unix_nanos: i64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MetricsRangeFormField {
    Apply,
    Preset,
    From,
    To,
}

impl MetricsRangeFormField {
    const ALL: [Self; 4] = [Self::Apply, Self::Preset, Self::From, Self::To];
}

#[derive(Clone, Debug)]
struct MetricsRangeForm {
    selected: usize,
    preset: MetricsRange,
    custom: bool,
    from: TextEditState,
    to: TextEditState,
    editing: bool,
    editing_original: Option<String>,
    error: Option<String>,
}

impl MetricsRangeForm {
    fn new(
        range: MetricsRange,
        loaded_range: Option<crate::model::local_observability::LocalMetricTimeRange>,
    ) -> Self {
        let exact_range = match range {
            MetricsRange::Custom(range) => range,
            _ => loaded_range.unwrap_or_else(|| metrics::current_range(range)),
        };
        Self {
            selected: 0,
            preset: if range.is_custom() {
                MetricsRange::Minutes15
            } else {
                range
            },
            custom: range.is_custom(),
            from: TextEditState::new(&format_metrics_range_input(exact_range.from_unix_nanos)),
            to: TextEditState::new(&format_metrics_range_input(exact_range.to_unix_nanos)),
            editing: false,
            editing_original: None,
            error: None,
        }
    }

    fn selected_field(&self) -> MetricsRangeFormField {
        MetricsRangeFormField::ALL[self.selected.min(MetricsRangeFormField::ALL.len() - 1)]
    }

    fn move_focus(&mut self, forward: bool) {
        self.selected = if forward {
            (self.selected + 1) % MetricsRangeFormField::ALL.len()
        } else {
            (self.selected + MetricsRangeFormField::ALL.len() - 1)
                % MetricsRangeFormField::ALL.len()
        };
        self.error = None;
    }

    fn editor(&self) -> Option<&TextEditState> {
        match self.selected_field() {
            MetricsRangeFormField::From => Some(&self.from),
            MetricsRangeFormField::To => Some(&self.to),
            _ => None,
        }
    }

    fn editor_mut(&mut self) -> Option<&mut TextEditState> {
        match self.selected_field() {
            MetricsRangeFormField::From => Some(&mut self.from),
            MetricsRangeFormField::To => Some(&mut self.to),
            _ => None,
        }
    }

    fn cycle_preset(&mut self, forward: bool) {
        self.preset = if forward {
            self.preset.next()
        } else {
            self.preset.previous()
        };
        self.custom = false;
        self.error = None;
    }

    fn begin_edit(&mut self) {
        let Some(editor) = self.editor() else {
            return;
        };
        self.editing_original = Some(editor.draft.clone());
        self.editing = true;
        self.custom = true;
        self.error = None;
    }

    fn finish_edit(&mut self) {
        self.editing = false;
        self.editing_original = None;
    }

    fn cancel_edit(&mut self) {
        let original = self.editing_original.take();
        if let Some(original) = original
            && let Some(editor) = self.editor_mut()
        {
            *editor = TextEditState::new(&original);
        }
        self.editing = false;
    }
}

struct TuiApp {
    should_quit: bool,
    active_workspace: Workspace,
    ops: OpsWorkspace,
    dev_primary: DevView,
    dev_focus: DevView,
    mode: ModeStack,
    leader: LeaderState,
    quit_choice: QuitChoice,
    help_scroll: usize,
    help_content_height: Cell<usize>,
    help_viewport_height: Cell<usize>,
    palette: CommandPalette,
    command_options: CommandOptions,
    command_form: Option<CommandReviewForm>,
    command_form_memory: HashMap<String, CommandFormValues>,
    session_form: Option<SessionReviewForm>,
    server_form_memory: HashMap<String, ServerFormValues>,
    repl_form_memory: HashMap<String, ReplFormValues>,
    command_run: Option<CommandRun>,
    completed_jobs: VecDeque<CommandRun>,
    selected_job: usize,
    server: LocalServerService,
    pending_server_restart: Option<ServerFormValues>,
    repl: ReplState,
    pending_repl_restart: Option<ReplFormValues>,
    agent_actions: Option<AgentActionsState>,
    metrics_range_form: Option<MetricsRangeForm>,
    next_command_id: u64,
    selected_target: SelectedTarget,
    context_switcher: ContextSwitcherState,
    context_executor: Option<Arc<TuiContextExecutor>>,
    auth_prompt: Option<AuthPromptState>,
    layout: TuiLayoutState,
    scrollbar_dragging: Option<ScrollbarTarget>,
    geometry: UiGeometry,
    preferences_path: PathBuf,
    preferences_error: Option<String>,
}

impl TuiApp {
    fn from_launch(launch: TuiLaunchConfig) -> Self {
        let selected_target =
            SelectedTarget::from_context(launch.initial_context.as_ref(), &launch.base_flags);
        let active_workspace =
            if selected_target.context.dev_eligible && selected_target.context.uses_local_server {
                Workspace::Dev
            } else {
                Workspace::Ops
            };
        let server = LocalServerService::from_launch(&launch);
        let preferences_path = tui_preferences_path(&selected_target.context.config_dir);
        let (preferences, preferences_error) = load_tui_preferences(&preferences_path);
        let mut layout = TuiLayoutState::default();
        let mut ops = OpsWorkspace::default();
        if let Some(preferences) = preferences {
            preferences.apply(&mut layout, &mut ops.agents.table);
        }
        let targets = context_targets_from_launch(&launch).unwrap_or_else(|error| {
            vec![TuiContextTarget::error(format!(
                "failed to load context targets: {error:#}"
            ))]
        });
        Self {
            should_quit: false,
            active_workspace,
            ops,
            dev_primary: DevView::BuildDeploy,
            dev_focus: DevView::BuildDeploy,
            mode: ModeStack::default(),
            leader: LeaderState::default(),
            quit_choice: QuitChoice::default(),
            help_scroll: 0,
            help_content_height: Cell::new(0),
            help_viewport_height: Cell::new(0),
            palette: CommandPalette::default(),
            command_options: CommandOptions::default(),
            command_form: None,
            command_form_memory: HashMap::new(),
            session_form: None,
            server_form_memory: HashMap::new(),
            repl_form_memory: HashMap::new(),
            command_run: None,
            completed_jobs: VecDeque::new(),
            selected_job: 0,
            server,
            pending_server_restart: None,
            repl: ReplState::default(),
            pending_repl_restart: None,
            agent_actions: None,
            metrics_range_form: None,
            next_command_id: 1,
            selected_target,
            context_switcher: ContextSwitcherState::new(targets),
            context_executor: None,
            auth_prompt: None,
            layout,
            scrollbar_dragging: None,
            geometry: UiGeometry::default(),
            preferences_path,
            preferences_error,
        }
    }

    fn handle_event(&mut self, event: TuiEvent, event_tx: &TuiEventSender) {
        match event {
            TuiEvent::Terminal(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                self.handle_key_with_events(key, Some(event_tx));
            }
            TuiEvent::Terminal(Event::Resize(cols, rows)) => {
                self.resize_nested_sessions(cols, rows)
            }
            TuiEvent::Terminal(Event::Mouse(mouse)) => self.handle_mouse(mouse, Some(event_tx)),
            TuiEvent::Terminal(_) => {}
            TuiEvent::NestedCli { target, event } => {
                self.handle_nested_cli_event(target, event, event_tx)
            }
            TuiEvent::SpinnerTick(command_id) => self.handle_spinner_tick(command_id),
            TuiEvent::ServerSpinnerTick(server_id) => self.handle_server_spinner_tick(server_id),
            TuiEvent::Ops(event) => self.handle_ops_event(event, event_tx),
            TuiEvent::ContextSwitchFinished { generation, result } => {
                self.finish_context_switch(generation, result, event_tx)
            }
            TuiEvent::ContextEnvironmentListFinished {
                generation,
                server_key,
                result,
            } => self.finish_context_environment_list(generation, server_key, result),
            TuiEvent::ContextEnvironmentListTick { generation } => {
                self.handle_context_environment_list_tick(generation);
            }
            TuiEvent::AuthPromptStarted { url, .. } => {
                self.auth_prompt = Some(AuthPromptState { url });
            }
            TuiEvent::AuthPromptFinished => {
                self.auth_prompt = None;
            }
        }
    }

    fn handle_ops_event(&mut self, event: OpsEvent, event_tx: &TuiEventSender) {
        match event {
            OpsEvent::AgentRefreshTick => self.refresh_agents(Some(event_tx)),
            OpsEvent::AgentRefreshSpinnerTick { generation } => {
                if self.ops.agents.refresh_running
                    && generation == self.ops.agents.refresh_generation
                {
                    self.ops.agents.refresh_spinner_frame =
                        self.ops.agents.refresh_spinner_frame.wrapping_add(1);
                }
            }
            OpsEvent::AgentRefreshFinished {
                generation,
                append,
                result,
            } => self.finish_agent_refresh(generation, append, result),
            OpsEvent::EnvironmentRefreshFinished { generation, result } => {
                self.finish_ops_environment_refresh(generation, result)
            }
            OpsEvent::OverviewObservabilityFinished { generation, result } => {
                self.finish_overview_observability(generation, result)
            }
            OpsEvent::DeploymentsRefreshFinished { generation, result } => {
                let (context_id, result, logs) = result.into_parts();
                self.ops.deployments.finish(
                    generation,
                    context_id,
                    result.map_err(|error| agent_refresh_error(error, logs)),
                );
            }
            OpsEvent::MetricsRefreshTick => {
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics
                    && self.ops.metrics.live
                {
                    self.refresh_metrics_live(Some(event_tx));
                }
            }
            OpsEvent::MetricsRefreshFinished { generation, result } => {
                self.finish_metrics_refresh(generation, result)
            }
            OpsEvent::OplogRefreshFinished { generation, result } => {
                self.finish_oplog_refresh(generation, result)
            }
            OpsEvent::ConfigurationRefreshFinished { generation, result } => {
                self.finish_configuration_refresh(generation, result)
            }
            OpsEvent::StreamMessage {
                generation,
                message,
            } => {
                let visible = self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Stream;
                self.ops.stream.apply_message(generation, message, visible);
            }
            OpsEvent::StreamSessionFinished { generation, result } => {
                let (context_id, result, logs) = result.into_parts();
                self.ops.stream.finish(
                    generation,
                    context_id,
                    result.map_err(|error| agent_refresh_error(error, logs)),
                );
            }
            OpsEvent::SshConnected { generation, result } => {
                self.finish_ssh_connect(generation, result)
            }
            OpsEvent::SshCompletionFinished {
                generation,
                line,
                cursor,
                candidates,
            } => self
                .ops
                .ssh
                .finish_completion(generation, line, cursor, candidates),
            OpsEvent::SshCommandFinished { generation, result } => {
                self.finish_ssh_command(generation, result)
            }
        }
    }

    fn handle_nested_cli_event(
        &mut self,
        target: NestedCliTarget,
        event: NestedCliEvent,
        event_tx: &TuiEventSender,
    ) {
        match (target, event) {
            (NestedCliTarget::Command, NestedCliEvent::Output(bytes)) => {
                self.append_command_output(&bytes)
            }
            (NestedCliTarget::Command, NestedCliEvent::OutputClosed(Some(error))) => {
                self.append_local_command_line(format!("output closed: {error}"));
            }
            (NestedCliTarget::Command, NestedCliEvent::OutputClosed(None)) => {}
            (NestedCliTarget::Command, NestedCliEvent::Exited(exit)) => {
                self.finish_command(exit, event_tx)
            }
            (NestedCliTarget::Server, NestedCliEvent::Output(bytes)) => {
                self.server.run.terminal.feed(&bytes)
            }
            (NestedCliTarget::Server, NestedCliEvent::OutputClosed(Some(error))) => {
                self.server
                    .run
                    .terminal
                    .feed_local_line(format!("server output closed: {error}"));
            }
            (NestedCliTarget::Server, NestedCliEvent::OutputClosed(None)) => {}
            (NestedCliTarget::Server, NestedCliEvent::Exited(exit)) => {
                self.finish_server(exit, event_tx)
            }
            (NestedCliTarget::Repl, NestedCliEvent::Output(bytes)) => {
                self.append_repl_output(&bytes)
            }
            (NestedCliTarget::Repl, NestedCliEvent::OutputClosed(error)) => {
                self.handle_repl_output_closed(error)
            }
            (NestedCliTarget::Repl, NestedCliEvent::Exited(exit)) => {
                self.finish_repl(exit, event_tx)
            }
        }
    }

    #[cfg(test)]
    fn handle_key(&mut self, key: KeyEvent) {
        self.handle_key_with_events(key, None);
    }

    fn handle_key_with_events(&mut self, key: KeyEvent, event_tx: Option<&TuiEventSender>) {
        match self.mode.current() {
            InteractionMode::Normal => self.handle_global_key(key, event_tx),
            InteractionMode::Leader => self.handle_leader_key(key, event_tx),
            InteractionMode::Layout => self.handle_layout_key(key),
            InteractionMode::Jobs => self.handle_jobs_key(key),
            InteractionMode::QuitBlocked => self.handle_quit_blocked_key(key),
            InteractionMode::Palette => self.handle_palette_key(key, event_tx),
            InteractionMode::CommandForm => self.handle_command_form_key(key, event_tx),
            InteractionMode::SessionForm => self.handle_session_form_key(key, event_tx),
            InteractionMode::ContextPicker => self.handle_context_picker_key(key, event_tx),
            InteractionMode::ContextSwitchConfirm => {
                self.handle_context_switch_confirm_key(key, event_tx)
            }
            InteractionMode::Help => self.handle_help_key(key),
            InteractionMode::AgentFilter => self.handle_agent_filter_key(key, event_tx),
            InteractionMode::AgentDatasetFilter => {
                self.handle_agent_dataset_filter_key(key, event_tx)
            }
            InteractionMode::AgentColumns => self.handle_agent_columns_key(key),
            InteractionMode::AgentActions => self.handle_agent_actions_key(key, event_tx),
            InteractionMode::OplogFilter => self.handle_oplog_filter_key(key, event_tx),
            InteractionMode::MetricsRange => self.handle_metrics_range_key(key, event_tx),
            InteractionMode::TerminalInput => self.handle_terminal_input_key(key),
            InteractionMode::TerminalScrollback => self.handle_terminal_scrollback_key(key),
            InteractionMode::SshInput => self.handle_ssh_input_key(key, event_tx),
        }
    }

    fn handle_global_key(&mut self, key: KeyEvent, event_tx: Option<&TuiEventSender>) {
        if self.handle_modified_shortcut(key, event_tx) {
            return;
        }
        if self.handle_ops_page_key(key, event_tx) {
            return;
        }
        match key.code {
            KeyCode::Up
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(
                        self.ops.current_route(),
                        OpsRoute::Root | OpsRoute::DeploymentHistory
                    ) =>
            {
                self.move_deployment_selection(false)
            }
            KeyCode::Down
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(
                        self.ops.current_route(),
                        OpsRoute::Root | OpsRoute::DeploymentHistory
                    ) =>
            {
                self.move_deployment_selection(true)
            }
            KeyCode::Enter
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(
                        self.ops.current_route(),
                        OpsRoute::Root | OpsRoute::DeploymentHistory
                    ) =>
            {
                self.open_selected_deployment(event_tx)
            }
            KeyCode::Enter
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(self.ops.current_route(), OpsRoute::DeploymentRevision(_)) =>
            {
                self.compare_deployment_with_predecessor(event_tx)
            }
            KeyCode::Up
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(self.ops.current_route(), OpsRoute::DeploymentCompare(_)) =>
            {
                self.move_deployment_change_selection(false)
            }
            KeyCode::Down
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(self.ops.current_route(), OpsRoute::DeploymentCompare(_)) =>
            {
                self.move_deployment_change_selection(true)
            }
            KeyCode::Left
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(self.ops.current_route(), OpsRoute::DeploymentCompare(_)) =>
            {
                self.move_deployment_compare_revision(false, event_tx)
            }
            KeyCode::Right
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(self.ops.current_route(), OpsRoute::DeploymentCompare(_)) =>
            {
                self.move_deployment_compare_revision(true, event_tx)
            }
            KeyCode::Tab | KeyCode::BackTab
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(self.ops.current_route(), OpsRoute::DeploymentCompare(_)) =>
            {
                self.toggle_deployment_compare_focus()
            }
            KeyCode::Up
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(self.ops.current_route(), OpsRoute::DeploymentRevision(_)) =>
            {
                if let OpsRoute::DeploymentRevision(revision) = self.ops.current_route() {
                    self.ops
                        .deployments
                        .move_explorer_selection(false, *revision);
                }
            }
            KeyCode::Down
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(self.ops.current_route(), OpsRoute::DeploymentRevision(_)) =>
            {
                if let OpsRoute::DeploymentRevision(revision) = self.ops.current_route() {
                    self.ops
                        .deployments
                        .move_explorer_selection(true, *revision);
                }
            }
            KeyCode::PageUp
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(self.ops.current_route(), OpsRoute::DeploymentRevision(_)) =>
            {
                if self.ops.deployments.explorer_focus == DeploymentExplorerFocus::Details {
                    self.ops.deployments.scroll_up(10);
                } else if let OpsRoute::DeploymentRevision(revision) = self.ops.current_route() {
                    let revision = *revision;
                    for _ in 0..10 {
                        self.ops
                            .deployments
                            .move_explorer_selection(false, revision);
                    }
                }
            }
            KeyCode::PageDown
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(self.ops.current_route(), OpsRoute::DeploymentRevision(_)) =>
            {
                if self.ops.deployments.explorer_focus == DeploymentExplorerFocus::Details {
                    self.ops.deployments.scroll_down(10);
                } else if let OpsRoute::DeploymentRevision(revision) = self.ops.current_route() {
                    let revision = *revision;
                    for _ in 0..10 {
                        self.ops.deployments.move_explorer_selection(true, revision);
                    }
                }
            }
            KeyCode::Home
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(self.ops.current_route(), OpsRoute::DeploymentRevision(_)) =>
            {
                match self.ops.deployments.explorer_focus {
                    DeploymentExplorerFocus::Kinds => {
                        self.ops.deployments.selected_kind = 0;
                        self.ops.deployments.selected_entity = 0;
                    }
                    DeploymentExplorerFocus::Entries => {
                        self.ops.deployments.selected_entity = 0;
                    }
                    DeploymentExplorerFocus::Details => self.ops.deployments.scroll = 0,
                }
            }
            KeyCode::End
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(self.ops.current_route(), OpsRoute::DeploymentRevision(_)) =>
            {
                match self.ops.deployments.explorer_focus {
                    DeploymentExplorerFocus::Kinds => {
                        self.ops.deployments.selected_kind = deployments::DeploymentEntityKind::ALL
                            .len()
                            .saturating_sub(1);
                        self.ops.deployments.selected_entity = 0;
                    }
                    DeploymentExplorerFocus::Entries => {
                        if let OpsRoute::DeploymentRevision(revision) = self.ops.current_route() {
                            self.ops.deployments.selected_entity = self
                                .ops
                                .deployments
                                .entities_for(*revision)
                                .count()
                                .saturating_sub(1);
                        }
                    }
                    DeploymentExplorerFocus::Details => self.ops.deployments.scroll_to_end(),
                }
            }
            KeyCode::Up
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Stream =>
            {
                self.ops.stream.scroll_up(1)
            }
            KeyCode::Down
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Stream =>
            {
                self.ops.stream.scroll_down(1)
            }
            KeyCode::PageUp
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Stream =>
            {
                self.ops.stream.scroll_up(10)
            }
            KeyCode::PageDown
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Stream =>
            {
                self.ops.stream.scroll_down(10)
            }
            KeyCode::Home
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Stream =>
            {
                self.ops.stream.scroll_to_start()
            }
            KeyCode::End
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Stream =>
            {
                self.ops.stream.follow_latest()
            }
            KeyCode::Up
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Oplog
                    && self.oplog_list_focused() =>
            {
                self.move_oplog_selection(false)
            }
            KeyCode::Down
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Oplog
                    && self.oplog_list_focused() =>
            {
                self.move_oplog_selection(true)
            }
            KeyCode::PageUp if self.oplog_list_focused() => self.move_oplog_selection_by(10, false),
            KeyCode::PageDown if self.oplog_list_focused() => {
                self.move_oplog_selection_by(10, true)
            }
            KeyCode::Home if self.oplog_list_focused() => self.select_first_oplog_entry(),
            KeyCode::End if self.oplog_list_focused() => self.select_last_oplog_entry(),
            KeyCode::Up if self.oplog_details_focused() => self.scroll_oplog_details_up(1),
            KeyCode::Down if self.oplog_details_focused() => self.scroll_oplog_details_down(1),
            KeyCode::PageUp if self.oplog_details_focused() => self.scroll_oplog_details_up(10),
            KeyCode::PageDown if self.oplog_details_focused() => self.scroll_oplog_details_down(10),
            KeyCode::Home if self.oplog_details_focused() => self.ops.oplog.details_scroll = 0,
            KeyCode::End if self.oplog_details_focused() => self.scroll_oplog_details_bottom(),
            KeyCode::Left
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Oplog =>
            {
                self.set_oplog_representation(self.ops.oplog.representation.previous(), event_tx)
            }
            KeyCode::Right
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Oplog =>
            {
                self.set_oplog_representation(self.ops.oplog.representation.next(), event_tx)
            }
            KeyCode::Left
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics
                    && self.metrics_chart_inspection_active()
                    && key.modifiers.contains(KeyModifiers::SHIFT) =>
            {
                self.move_metrics_chart_cursor(false)
            }
            KeyCode::Right
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics
                    && self.metrics_chart_inspection_active()
                    && key.modifiers.contains(KeyModifiers::SHIFT) =>
            {
                self.move_metrics_chart_cursor(true)
            }
            KeyCode::Left
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics
                    && key.modifiers.is_empty()
                    && matches!(self.ops.current_route(), OpsRoute::Root) =>
            {
                self.set_metrics_mode(self.ops.metrics.mode.previous(), event_tx);
            }
            KeyCode::Right
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics
                    && key.modifiers.is_empty()
                    && matches!(self.ops.current_route(), OpsRoute::Root) =>
            {
                self.set_metrics_mode(self.ops.metrics.mode.next(), event_tx);
            }
            KeyCode::Up
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics
                    && matches!(self.ops.current_route(), OpsRoute::Root) =>
            {
                self.move_metrics_selection(false, event_tx)
            }
            KeyCode::Down
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics
                    && matches!(self.ops.current_route(), OpsRoute::Root) =>
            {
                self.move_metrics_selection(true, event_tx)
            }
            KeyCode::Up
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Configuration =>
            {
                self.move_configuration_selection(false, event_tx)
            }
            KeyCode::Down
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Configuration =>
            {
                self.move_configuration_selection(true, event_tx)
            }
            KeyCode::Left
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Configuration
                    && key.modifiers.is_empty() =>
            {
                self.ops
                    .configuration
                    .select_scope(self.ops.configuration.scope.previous());
                self.refresh_configuration(event_tx, false);
            }
            KeyCode::Right
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Configuration
                    && key.modifiers.is_empty() =>
            {
                self.ops
                    .configuration
                    .select_scope(self.ops.configuration.scope.next());
                self.refresh_configuration(event_tx, false);
            }
            KeyCode::Esc if self.active_workspace == Workspace::Ops => {
                if self.ops.pop_route() {
                    self.finish_ops_route_unwind(event_tx);
                }
            }
            KeyCode::Enter
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics
                    && self.metrics_chart_inspection_active() =>
            {
                self.open_metric_sample_in_oplog(event_tx)
            }
            KeyCode::Enter
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Oplog
                    && self.ops.oplog.input_kind == OplogInputKind::Server =>
            {
                self.apply_oplog_query(event_tx)
            }
            KeyCode::Enter
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics
                    && self.ops.metrics.mode == MetricsMode::Dashboard
                    && matches!(self.ops.current_route(), OpsRoute::Root) =>
            {
                self.open_selected_metric_panel()
            }
            KeyCode::Enter
                if self.active_workspace == Workspace::Ops
                    && matches!(self.ops.current_route(), OpsRoute::Ssh(_))
                    && self.ops.ssh.status == SshStatus::Ready =>
            {
                self.mode.replace(InteractionMode::SshInput)
            }
            KeyCode::PageUp
                if self.active_workspace == Workspace::Ops
                    && matches!(self.ops.current_route(), OpsRoute::Ssh(_)) =>
            {
                self.ops.ssh.scroll_up(10)
            }
            KeyCode::PageDown
                if self.active_workspace == Workspace::Ops
                    && matches!(self.ops.current_route(), OpsRoute::Ssh(_)) =>
            {
                self.ops.ssh.scroll_down(10)
            }
            KeyCode::Enter if self.focused_terminal_is_running() => self.enter_terminal_input(),
            KeyCode::PageUp if self.active_workspace == Workspace::Dev => {
                self.scroll_terminal_up(10);
                self.mode.push(InteractionMode::TerminalScrollback);
            }
            KeyCode::PageDown if self.active_workspace == Workspace::Dev => {
                self.scroll_terminal_down(10);
                self.mode.push(InteractionMode::TerminalScrollback);
            }
            KeyCode::Home if self.active_workspace == Workspace::Dev => {
                self.scroll_terminal_top();
                self.mode.push(InteractionMode::TerminalScrollback);
            }
            KeyCode::End if self.active_workspace == Workspace::Dev => {
                self.scroll_terminal_bottom();
                self.mode.push(InteractionMode::TerminalScrollback);
            }
            KeyCode::Enter if self.agent_list_focused() => self.open_selected_agent_actions(),
            KeyCode::Up if self.ops_document_focused() => self.scroll_agent_details_up(1),
            KeyCode::Down if self.ops_document_focused() => self.scroll_agent_details_down(1),
            KeyCode::PageUp if self.ops_document_focused() => self.scroll_agent_details_up(10),
            KeyCode::PageDown if self.ops_document_focused() => self.scroll_agent_details_down(10),
            KeyCode::Home if self.ops_document_focused() => self.ops.agents.details_scroll = 0,
            KeyCode::End if self.ops_document_focused() => self.scroll_agent_details_bottom(),
            KeyCode::Up if self.agent_list_focused() => self.select_previous_agent(),
            KeyCode::Down if self.agent_list_focused() => self.select_next_agent(),
            KeyCode::PageUp if self.agent_list_focused() => self.select_previous_agent_page(),
            KeyCode::PageDown if self.agent_list_focused() => self.select_next_agent_page(),
            KeyCode::Home if self.agent_list_focused() => self.select_first_agent(),
            KeyCode::End if self.agent_list_focused() => self.select_last_agent(),
            KeyCode::Up if self.agent_details_focused() => self.scroll_agent_details_up(1),
            KeyCode::Down if self.agent_details_focused() => self.scroll_agent_details_down(1),
            KeyCode::PageUp if self.agent_details_focused() => self.scroll_agent_details_up(10),
            KeyCode::PageDown if self.agent_details_focused() => self.scroll_agent_details_down(10),
            KeyCode::Home if self.agent_details_focused() => self.ops.agents.details_scroll = 0,
            KeyCode::End if self.agent_details_focused() => self.scroll_agent_details_bottom(),
            KeyCode::Left if self.agent_list_focused() => self.ops.agents.table.pan_left(),
            KeyCode::Right if self.agent_list_focused() => {
                self.ops.agents.table.pan_right_to_width(
                    self.ops.agents.table_virtual_width.get(),
                    self.ops.agents.table_viewport_width.get(),
                )
            }
            KeyCode::Tab => self.focus_next_pane(),
            KeyCode::BackTab => self.focus_previous_pane(),
            KeyCode::Backspace
                if self.agent_list_focused() && !self.ops.agents.query.is_empty() =>
            {
                self.mode.replace(InteractionMode::AgentFilter);
                self.ops.agents.query.pop();
                self.ops.agents.reset_selection();
            }
            KeyCode::Char(character)
                if self.agent_list_focused()
                    && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
                    && (!character.is_whitespace() || !self.ops.agents.query.is_empty()) =>
            {
                self.mode.replace(InteractionMode::AgentFilter);
                self.ops.agents.query.push(character);
                self.ops.agents.reset_selection();
            }
            KeyCode::Backspace
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Oplog
                    && self.ops.oplog.input_kind == OplogInputKind::Loaded
                    && !self.ops.oplog.loaded_filter.is_empty() =>
            {
                self.mode.replace(InteractionMode::OplogFilter);
                self.ops.oplog.loaded_filter.pop();
                self.oplog_filter_changed();
            }
            KeyCode::Backspace
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Oplog
                    && self.ops.oplog.input_kind == OplogInputKind::Server
                    && !self.ops.oplog.query.is_empty() =>
            {
                self.mode.replace(InteractionMode::OplogFilter);
                self.ops.oplog.query.pop();
            }
            KeyCode::Char(character)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Oplog
                    && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
                    && (!character.is_whitespace() || !self.ops.oplog.query.is_empty()) =>
            {
                self.mode.replace(InteractionMode::OplogFilter);
                match self.ops.oplog.input_kind {
                    OplogInputKind::Loaded => {
                        self.ops.oplog.loaded_filter.push(character);
                        self.oplog_filter_changed();
                    }
                    OplogInputKind::Server => self.ops.oplog.query.push(character),
                }
            }
            _ => {}
        }
    }

    fn handle_ops_page_key(&mut self, key: KeyEvent, event_tx: Option<&TuiEventSender>) -> bool {
        if self.active_workspace != Workspace::Ops {
            return false;
        }
        let input = match key.code {
            KeyCode::Up => OverviewInput::Previous,
            KeyCode::Down => OverviewInput::Next,
            KeyCode::Enter => OverviewInput::Open,
            _ => return false,
        };
        let issues = self.overview_issues();
        let result = self.ops.handle_overview_input(input, &issues);
        self.apply_overview_input_result(result, event_tx)
    }

    fn handle_modified_shortcut(
        &mut self,
        key: KeyEvent,
        event_tx: Option<&TuiEventSender>,
    ) -> bool {
        match key.code {
            KeyCode::Char('q') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.request_quit();
            }
            KeyCode::Char('x') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.open_leader();
            }
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.open_palette(self.palette.scope);
            }
            KeyCode::Char('h') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.open_help();
            }
            KeyCode::Char('r')
                if self.active_workspace == Workspace::Ops
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                match self.ops.active_destination() {
                    OpsDestination::Overview => self.refresh_overview(event_tx, true),
                    OpsDestination::Deployments => self.refresh_deployments(event_tx),
                    OpsDestination::Agents => self.refresh_agents(event_tx),
                    OpsDestination::Oplog => self.refresh_oplog(event_tx),
                    OpsDestination::Metrics => self.refresh_metrics(event_tx),
                    OpsDestination::Configuration => self.refresh_configuration(event_tx, true),
                    OpsDestination::Stream => {}
                }
            }
            KeyCode::Char('k')
                if self.active_workspace == Workspace::Ops
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.toggle_stream_session(event_tx)
            }
            KeyCode::Char('a')
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.ops.open_deployment_history();
                self.ops.deployments.table_first_visible.set(0);
            }
            KeyCode::Char('n')
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Oplog
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.load_more_oplog(event_tx)
            }
            KeyCode::Char('g')
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Oplog
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.stop_oplog()
            }
            KeyCode::Char('o')
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Oplog
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.set_oplog_order(self.ops.oplog.order.toggle());
            }
            KeyCode::Enter
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Oplog
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.load_selected_oplog_context(event_tx);
            }
            KeyCode::Char('f')
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Oplog
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.ops.oplog.input_kind = OplogInputKind::Loaded;
                self.mode.replace(InteractionMode::OplogFilter);
            }
            KeyCode::Char('s')
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Oplog
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.ops.oplog.input_kind = OplogInputKind::Server;
                self.mode.replace(InteractionMode::OplogFilter);
            }
            KeyCode::Char('s')
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                let source = match self.ops.metrics.source {
                    crate::model::local_observability::LocalMetricSource::Agents => {
                        crate::model::local_observability::LocalMetricSource::Services
                    }
                    crate::model::local_observability::LocalMetricSource::Services => {
                        crate::model::local_observability::LocalMetricSource::Agents
                    }
                };
                self.set_metrics_source(source, event_tx);
            }
            KeyCode::Char('t')
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.open_metrics_range_form();
            }
            KeyCode::Char('l')
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.set_metrics_live(!self.ops.metrics.live, event_tx);
            }
            KeyCode::Char(' ')
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics
                    && self.ops.metrics.mode == MetricsMode::Explore
                    && self.ops.metrics.focus == MetricsFocus::Series
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.toggle_metrics_series(event_tx);
            }
            KeyCode::Char(' ')
                if self.agent_list_focused() && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.toggle_selected_agent();
            }
            KeyCode::Char('f')
                if self.agent_list_focused() && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.open_agent_dataset_filter();
            }
            KeyCode::Char('a')
                if self.agent_list_focused() && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.include_filtered_agents();
            }
            KeyCode::Char('n')
                if self.agent_list_focused() && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.exclude_filtered_agents();
            }
            KeyCode::Char('l')
                if self.agent_list_focused() && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.load_more_agents(event_tx);
            }
            _ => return false,
        }
        true
    }

    fn handle_palette_key(&mut self, key: KeyEvent, event_tx: Option<&TuiEventSender>) {
        if key.code == KeyCode::Char('p') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return;
        }
        if key.code == KeyCode::Char('x') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_leader();
            return;
        }
        if key.code == KeyCode::Char('h') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_help();
            return;
        }
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.request_quit();
            return;
        }
        match key.code {
            KeyCode::Esc => self.close_palette(),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.close_palette();
            }
            KeyCode::Backspace => self.palette.backspace(),
            KeyCode::Left => self.set_palette_scope(self.palette.scope.previous()),
            KeyCode::Right => self.set_palette_scope(self.palette.scope.next()),
            KeyCode::Down | KeyCode::Tab => {
                let action_count = self.filtered_actions().len();
                self.palette.next(action_count);
            }
            KeyCode::Up | KeyCode::BackTab => {
                let action_count = self.filtered_actions().len();
                self.palette.previous(action_count);
            }
            KeyCode::Enter => {
                if let Some(action) = self.filtered_actions().get(self.palette.selected).copied() {
                    self.execute_palette_action(action.id, event_tx);
                }
            }
            KeyCode::Char(character)
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                self.palette.push(character);
            }
            _ => {}
        }
    }

    fn handle_context_picker_key(&mut self, key: KeyEvent, event_tx: Option<&TuiEventSender>) {
        if self.context_switcher.environment_list_running {
            match key.code {
                KeyCode::Esc => self.cancel_context_environment_list(),
                KeyCode::Char('q') | KeyCode::Char('c')
                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    self.request_quit();
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Esc if self.context_switcher.mode == ContextPickerStep::AppEnvironments => {
                self.context_switcher.show_targets();
            }
            KeyCode::Esc => self.close_transient_mode(),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.close_transient_mode();
            }
            KeyCode::Down | KeyCode::Tab => self.context_switcher.next(),
            KeyCode::Up | KeyCode::BackTab => self.context_switcher.previous(),
            KeyCode::Enter => self.select_context_picker_row(event_tx),
            _ => {}
        }
    }

    fn handle_context_switch_confirm_key(
        &mut self,
        key: KeyEvent,
        event_tx: Option<&TuiEventSender>,
    ) {
        match key.code {
            KeyCode::Enter => {
                self.confirm_context_switch(event_tx);
            }
            KeyCode::Esc => {
                self.context_switcher.pending_action = None;
                self.context_switcher.waiting_for_dev_stop = false;
                self.close_transient_mode();
            }
            _ => {}
        }
    }

    fn handle_help_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.close_transient_mode(),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.close_transient_mode();
            }
            KeyCode::Up => self.help_scroll = self.help_scroll.saturating_sub(1),
            KeyCode::Down => self.scroll_help_down(1),
            KeyCode::PageUp => self.help_scroll = self.help_scroll.saturating_sub(10),
            KeyCode::PageDown => self.scroll_help_down(10),
            KeyCode::Home => self.help_scroll = 0,
            KeyCode::End => {
                self.help_scroll = self
                    .help_content_height
                    .get()
                    .saturating_sub(self.help_viewport_height.get())
            }
            _ => {}
        }
    }

    fn open_help(&mut self) {
        self.help_scroll = 0;
        self.mode.push(InteractionMode::Help);
    }

    fn scroll_help_down(&mut self, amount: usize) {
        let max = self
            .help_content_height
            .get()
            .saturating_sub(self.help_viewport_height.get());
        self.help_scroll = self.help_scroll.saturating_add(amount).min(max);
    }

    fn handle_agent_filter_key(&mut self, key: KeyEvent, event_tx: Option<&TuiEventSender>) {
        if self.handle_modified_shortcut(key, event_tx) {
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Enter => self.mode.replace(InteractionMode::Normal),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.mode.replace(InteractionMode::Normal);
            }
            KeyCode::Backspace => {
                self.ops.agents.query.pop();
                self.ops.agents.reset_selection();
            }
            KeyCode::Up => self.select_previous_agent(),
            KeyCode::Down => self.select_next_agent(),
            KeyCode::Tab | KeyCode::BackTab => self.cycle_ops_pane_focus(),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.ops.agents.query.clear();
                self.ops.agents.reset_selection();
            }
            KeyCode::Char(character)
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                self.ops.agents.query.push(character);
                self.ops.agents.reset_selection();
            }
            _ => {}
        }
    }

    fn handle_agent_dataset_filter_key(
        &mut self,
        key: KeyEvent,
        event_tx: Option<&TuiEventSender>,
    ) {
        if self.handle_modified_shortcut(key, event_tx) {
            return;
        }
        let Some(filter) = self.ops.agents.dataset_filter.as_mut() else {
            self.mode.replace(InteractionMode::Normal);
            return;
        };
        match key.code {
            KeyCode::Esc => {
                self.ops.agents.dataset_filter = None;
                self.mode.replace(InteractionMode::Normal);
            }
            KeyCode::Backspace => {
                filter.query.pop();
                filter.reset_filtered_selection();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                filter.query.clear();
                filter.reset_filtered_selection();
            }
            KeyCode::Up => filter.selected = filter.selected.saturating_sub(1),
            KeyCode::Down => {
                let choice_count = filter.filtered_indices().len();
                filter.selected = filter
                    .selected
                    .saturating_add(1)
                    .min(choice_count.saturating_sub(1));
            }
            KeyCode::Enter => {
                let selected = filter.selected_choice().cloned();
                self.ops.agents.dataset_filter = None;
                self.mode.replace(InteractionMode::Normal);
                if let Some(selected) = selected
                    && selected != self.ops.agents.dataset_scope
                {
                    self.ops.agents.dataset_scope = selected;
                    self.reset_agent_dataset();
                    self.refresh_agents(event_tx);
                }
            }
            KeyCode::Char(character)
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                filter.query.push(character);
                filter.reset_filtered_selection();
            }
            _ => {}
        }
    }

    fn handle_oplog_filter_key(&mut self, key: KeyEvent, event_tx: Option<&TuiEventSender>) {
        if self.handle_modified_shortcut(key, event_tx) {
            return;
        }
        match key.code {
            KeyCode::Esc => {
                if self.ops.oplog.input_kind == OplogInputKind::Server {
                    self.ops.oplog.query = self.ops.oplog.applied_query.text.clone();
                }
                self.mode.replace(InteractionMode::Normal);
            }
            KeyCode::Enter => {
                if self.ops.oplog.input_kind == OplogInputKind::Server {
                    self.apply_oplog_query(event_tx);
                }
                self.mode.replace(InteractionMode::Normal);
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.mode.replace(InteractionMode::Normal);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                match self.ops.oplog.input_kind {
                    OplogInputKind::Loaded => {
                        self.ops.oplog.loaded_filter.clear();
                        self.oplog_filter_changed();
                    }
                    OplogInputKind::Server => self.ops.oplog.query.clear(),
                }
            }
            KeyCode::Backspace => match self.ops.oplog.input_kind {
                OplogInputKind::Loaded => {
                    self.ops.oplog.loaded_filter.pop();
                    self.oplog_filter_changed();
                }
                OplogInputKind::Server => {
                    self.ops.oplog.query.pop();
                }
            },
            KeyCode::Up => self.move_oplog_selection(false),
            KeyCode::Down => self.move_oplog_selection(true),
            KeyCode::Tab | KeyCode::BackTab => self.cycle_ops_pane_focus(),
            KeyCode::Left => {
                self.set_oplog_representation(self.ops.oplog.representation.previous(), event_tx)
            }
            KeyCode::Right => {
                self.set_oplog_representation(self.ops.oplog.representation.next(), event_tx)
            }
            KeyCode::Char(character)
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                match self.ops.oplog.input_kind {
                    OplogInputKind::Loaded => {
                        self.ops.oplog.loaded_filter.push(character);
                        self.oplog_filter_changed();
                    }
                    OplogInputKind::Server => self.ops.oplog.query.push(character),
                }
            }
            _ => {}
        }
    }

    fn handle_leader_key(&mut self, key: KeyEvent, event_tx: Option<&TuiEventSender>) {
        if key.code == KeyCode::Esc {
            self.close_leader();
            return;
        }
        if key.code == KeyCode::Char('x') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.close_leader();
            return;
        }

        match self.leader.group {
            None => match key.code {
                KeyCode::Char('w') => self.leader.group = Some(LeaderGroup::Workspaces),
                KeyCode::Char('v') => self.leader.group = Some(LeaderGroup::Views),
                KeyCode::Char('l') => self.mode.replace(InteractionMode::Layout),
                KeyCode::Char('a') if self.mode.previous() == Some(InteractionMode::Palette) => {
                    self.palette.scope = PaletteScope::Context;
                    self.palette.selected = 0;
                    self.leader.group = None;
                    let fallback = self.default_mode();
                    self.mode.pop_or(fallback);
                }
                KeyCode::Char('a') => self.open_palette(PaletteScope::Context),
                KeyCode::Char('j') => self.open_jobs_palette(),
                KeyCode::Char('e') => self.open_context_picker(),
                _ => self.close_leader(),
            },
            Some(LeaderGroup::Workspaces) => match key.code {
                KeyCode::Char('n') => {
                    self.next_workspace();
                    self.close_leader();
                }
                KeyCode::Char('p') => {
                    self.previous_workspace();
                    self.close_leader();
                }
                KeyCode::Char('d') => {
                    self.active_workspace = Workspace::Dev;
                    self.close_leader();
                }
                KeyCode::Char('o') => {
                    self.open_ops_workspace(event_tx);
                    self.close_leader();
                }
                _ => self.close_leader(),
            },
            Some(LeaderGroup::Views) => {
                match (self.active_workspace, key.code) {
                    (Workspace::Dev, KeyCode::Char('b')) => {
                        self.open_dev_workspace(DevView::BuildDeploy)
                    }
                    (Workspace::Dev, KeyCode::Char('s')) => {
                        self.open_dev_workspace(DevView::Server)
                    }
                    (Workspace::Dev, KeyCode::Char('r')) => self.open_dev_workspace(DevView::Repl),
                    (Workspace::Ops, KeyCode::Char('o')) => {
                        self.select_ops_destination(OpsDestination::Overview, event_tx)
                    }
                    (Workspace::Ops, KeyCode::Char('a')) => {
                        self.select_ops_destination(OpsDestination::Agents, event_tx)
                    }
                    (Workspace::Ops, KeyCode::Char('l')) => {
                        self.select_ops_destination(OpsDestination::Oplog, event_tx)
                    }
                    (Workspace::Ops, KeyCode::Char('s')) => {
                        self.select_ops_destination(OpsDestination::Stream, event_tx)
                    }
                    (Workspace::Ops, KeyCode::Char('m')) => {
                        self.select_ops_destination(OpsDestination::Metrics, event_tx)
                    }
                    (Workspace::Ops, KeyCode::Char('d')) => {
                        self.select_ops_destination(OpsDestination::Deployments, event_tx)
                    }
                    (Workspace::Ops, KeyCode::Char('c')) => {
                        self.select_ops_destination(OpsDestination::Configuration, event_tx)
                    }
                    (Workspace::Ops, KeyCode::Char('n')) => {
                        self.ops.select_next();
                        self.refresh_active_ops_destination(event_tx)
                    }
                    (Workspace::Ops, KeyCode::Char('p')) => {
                        self.ops.select_previous();
                        self.refresh_active_ops_destination(event_tx)
                    }
                    _ => {}
                }
                self.close_leader();
            }
        }
    }

    fn handle_agent_columns_key(&mut self, key: KeyEvent) {
        let Some(chooser) = self.ops.agents.column_chooser.as_mut() else {
            self.mode.replace(InteractionMode::Normal);
            return;
        };
        match key.code {
            KeyCode::Esc => {
                self.ops.agents.column_chooser = None;
                self.mode.replace(InteractionMode::Normal);
            }
            KeyCode::Up => chooser.selected = chooser.selected.saturating_sub(1),
            KeyCode::Down => {
                chooser.selected = chooser
                    .selected
                    .saturating_add(1)
                    .min(AGENT_COLUMNS.len() - 1)
            }
            KeyCode::Char(' ')
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                chooser.toggle(&AGENT_COLUMNS, chooser.selected)
            }
            KeyCode::Enter => {
                if let Some(chooser) = self.ops.agents.column_chooser.take() {
                    chooser.apply(&mut self.ops.agents.table);
                    self.save_preferences();
                }
                self.mode.replace(InteractionMode::Normal);
            }
            _ => {}
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent, event_tx: Option<&TuiEventSender>) {
        if self.handle_scrollbar_mouse(mouse, event_tx) {
            return;
        }
        if self.mode == InteractionMode::Help {
            match mouse.kind {
                MouseEventKind::ScrollUp => self.help_scroll = self.help_scroll.saturating_sub(3),
                MouseEventKind::ScrollDown => self.scroll_help_down(3),
                _ => {}
            }
            return;
        }
        if self.mode == InteractionMode::Palette {
            let action_count = self.filtered_actions().len();
            match mouse.kind {
                MouseEventKind::ScrollUp => self.palette.previous(action_count),
                MouseEventKind::ScrollDown => self.palette.next(action_count),
                MouseEventKind::Down(MouseButton::Left) => {
                    self.click_region(mouse.column, mouse.row, event_tx)
                }
                _ => {}
            }
            return;
        }
        if self.mode == InteractionMode::QuitBlocked {
            if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                self.click_region(mouse.column, mouse.row, event_tx);
            }
            return;
        }
        if matches!(
            self.mode.current(),
            InteractionMode::CommandForm
                | InteractionMode::SessionForm
                | InteractionMode::MetricsRange
        ) {
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.scroll_region_under_pointer(mouse.column, mouse.row, 3, true, event_tx)
            }
            MouseEventKind::ScrollDown => {
                self.scroll_region_under_pointer(mouse.column, mouse.row, 3, false, event_tx)
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let target = self.drag_target_at(mouse.column, mouse.row);
                self.layout.dragging = target;
                self.layout.drag_origin = target.map(|_| (mouse.column, mouse.row));
                self.layout.drag_moved = false;
                if target.is_none() {
                    self.click_region(mouse.column, mouse.row, event_tx);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.layout.drag_moved |= self
                    .layout
                    .drag_origin
                    .is_some_and(|origin| origin != (mouse.column, mouse.row));
                self.drag_layout(mouse.column, mouse.row);
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.layout.drag_moved |= self
                    .layout
                    .drag_origin
                    .is_some_and(|origin| origin != (mouse.column, mouse.row));
                self.drag_layout(mouse.column, mouse.row);
                let activate_title = self.layout.dragging.is_some() && !self.layout.drag_moved;
                self.layout.dragging = None;
                self.layout.drag_origin = None;
                self.layout.drag_moved = false;
                if activate_title {
                    self.click_region_below_splits(mouse.column, mouse.row, event_tx);
                }
                self.save_preferences();
            }
            _ => {}
        }
    }

    fn handle_scrollbar_mouse(
        &mut self,
        mouse: MouseEvent,
        event_tx: Option<&TuiEventSender>,
    ) -> bool {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(target) = self.scrollbar_target_at(mouse.column, mouse.row) else {
                    return false;
                };
                self.scrollbar_dragging = Some(target);
                self.layout.dragging = None;
                self.drag_scrollbar(target, mouse.row, event_tx);
                true
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some(target) = self.scrollbar_dragging else {
                    return false;
                };
                self.drag_scrollbar(target, mouse.row, event_tx);
                true
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let Some(target) = self.scrollbar_dragging.take() else {
                    return false;
                };
                self.drag_scrollbar(target, mouse.row, event_tx);
                true
            }
            _ => false,
        }
    }

    fn scrollbar_target_at(&self, x: u16, y: u16) -> Option<ScrollbarTarget> {
        let RegionKind::Scrollbar(target) = self.geometry.hit_test(x, y)? else {
            return None;
        };
        match self.mode.current() {
            InteractionMode::Help if target == ScrollbarTarget::Help => Some(target),
            InteractionMode::Normal
            | InteractionMode::Layout
            | InteractionMode::AgentFilter
            | InteractionMode::OplogFilter
            | InteractionMode::TerminalInput
            | InteractionMode::TerminalScrollback
                if target != ScrollbarTarget::Help =>
            {
                Some(target)
            }
            _ => None,
        }
    }

    fn drag_scrollbar(
        &mut self,
        target: ScrollbarTarget,
        y: u16,
        event_tx: Option<&TuiEventSender>,
    ) {
        let Some(area) = self.geometry.region(RegionKind::Scrollbar(target)) else {
            return;
        };
        match target {
            ScrollbarTarget::Dev(view) => {
                self.active_workspace = Workspace::Dev;
                self.dev_focus = view;
                let screen = match view {
                    DevView::BuildDeploy => self.command_run.as_mut().map(|run| &mut run.terminal),
                    DevView::Server => Some(&mut self.server.run.terminal),
                    DevView::Repl => Some(&mut self.repl.run.screen),
                };
                if let Some(screen) = screen {
                    let top_line = scrollbar_value_from_pointer(area, y, screen.max_scrollback());
                    screen.set_scrollback(screen.max_scrollback().saturating_sub(top_line));
                    if screen.scrollback() > 0
                        && self.mode.current() != InteractionMode::TerminalScrollback
                    {
                        self.mode.push(InteractionMode::TerminalScrollback);
                    }
                }
            }
            ScrollbarTarget::OpsList => {
                if self.ops_oplog_focused() {
                    let count = self.oplog_visible_len();
                    if count == 0 {
                        return;
                    }
                    self.ops.oplog.focus = OplogFocus::List;
                    self.ops.oplog.selected =
                        scrollbar_value_from_pointer(area, y, count.saturating_sub(1));
                    self.ops.oplog.details_scroll = 0;
                    self.ops.oplog.reveal_selection(count);
                    return;
                }
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                {
                    let count = match self.ops.current_route() {
                        OpsRoute::Root => self.ops.deployments.history.len().min(RECENT_LIMIT),
                        OpsRoute::DeploymentHistory => self.ops.deployments.history.len(),
                        OpsRoute::DeploymentCompare(route) => self
                            .ops
                            .deployments
                            .changes(route.base_revision, route.target_revision)
                            .map_or(0, |changes| changes.len()),
                        _ => 0,
                    };
                    if count > 0 {
                        let selected =
                            scrollbar_value_from_pointer(area, y, count.saturating_sub(1));
                        if matches!(self.ops.current_route(), OpsRoute::DeploymentCompare(_)) {
                            self.ops.deployments.selected_change = selected;
                        } else {
                            self.ops.deployments.selected = selected;
                        }
                    }
                    return;
                }
                let count = self.filtered_agents().len();
                if count == 0 {
                    return;
                }
                self.ops.agents.focus = AgentOverviewFocus::List;
                self.ops.agents.selected =
                    scrollbar_value_from_pointer(area, y, count.saturating_sub(1));
                self.ops.agents.table.selected = self.ops.agents.selected;
                self.ops.agents.details_scroll = 0;
                self.ops.agents.reveal_selection(count);
            }
            ScrollbarTarget::OpsDetails | ScrollbarTarget::OpsDocument => {
                if target == ScrollbarTarget::OpsDetails && self.ops_oplog_focused() {
                    self.ops.oplog.focus = OplogFocus::Details;
                    let max = self
                        .ops
                        .oplog
                        .details_content_height
                        .get()
                        .saturating_sub(self.ops.oplog.details_viewport_height.get());
                    self.ops.oplog.details_scroll = scrollbar_value_from_pointer(area, y, max);
                    return;
                }
                if target == ScrollbarTarget::OpsDocument
                    && self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(self.ops.current_route(), OpsRoute::DeploymentRevision(_))
                {
                    let max = self
                        .ops
                        .deployments
                        .content_height
                        .get()
                        .saturating_sub(self.ops.deployments.viewport_height.get());
                    self.ops.deployments.scroll = scrollbar_value_from_pointer(area, y, max);
                    return;
                }
                if target == ScrollbarTarget::OpsDetails {
                    self.ops.agents.focus = AgentOverviewFocus::Details;
                }
                let max = self
                    .ops
                    .agents
                    .details_content_height
                    .get()
                    .saturating_sub(self.ops.agents.details_viewport_height.get());
                self.ops.agents.details_scroll = scrollbar_value_from_pointer(area, y, max);
            }
            ScrollbarTarget::OpsStream => {
                let max = self
                    .ops
                    .stream
                    .events
                    .len()
                    .saturating_sub(area.height as usize);
                let start = scrollbar_value_from_pointer(area, y, max);
                self.ops.stream.scroll_from_end = max.saturating_sub(start);
                self.ops.stream.follow = self.ops.stream.scroll_from_end == 0;
            }
            ScrollbarTarget::DeploymentKinds => {
                let count = deployments::DeploymentEntityKind::ALL.len();
                self.ops.deployments.explorer_focus = DeploymentExplorerFocus::Kinds;
                self.ops.deployments.selected_kind =
                    scrollbar_value_from_pointer(area, y, count.saturating_sub(1));
                self.ops.deployments.selected_entity = 0;
                self.ops.deployments.entity_first_visible.set(0);
                self.ops.deployments.scroll = 0;
            }
            ScrollbarTarget::DeploymentEntries => {
                let count = match self.ops.current_route() {
                    OpsRoute::DeploymentRevision(revision) => {
                        self.ops.deployments.entities_for(*revision).count()
                    }
                    _ => 0,
                };
                if count > 0 {
                    self.ops.deployments.explorer_focus = DeploymentExplorerFocus::Entries;
                    self.ops.deployments.selected_entity =
                        scrollbar_value_from_pointer(area, y, count.saturating_sub(1));
                    self.ops.deployments.scroll = 0;
                }
            }
            ScrollbarTarget::DeploymentDetails => {
                self.ops.deployments.explorer_focus = DeploymentExplorerFocus::Details;
                let max = self
                    .ops
                    .deployments
                    .content_height
                    .get()
                    .saturating_sub(self.ops.deployments.viewport_height.get());
                self.ops.deployments.scroll = scrollbar_value_from_pointer(area, y, max);
            }
            ScrollbarTarget::MetricsDashboard => {
                let count = self
                    .ops
                    .metrics
                    .dashboard
                    .as_ref()
                    .map(|dashboard| dashboard.panels.len())
                    .unwrap_or(0);
                if count > 0 {
                    let columns = self.ops.metrics.dashboard_columns.get().max(1);
                    let rows = count.div_ceil(columns);
                    let row = scrollbar_value_from_pointer(area, y, rows.saturating_sub(1));
                    let column = self.ops.metrics.selected_panel % columns;
                    self.ops.metrics.selected_panel = row
                        .saturating_mul(columns)
                        .saturating_add(column)
                        .min(count - 1);
                    self.ops.metrics.chart_cursor = None;
                }
            }
            ScrollbarTarget::MetricsFamilies => {
                let count = self.ops.metrics.families.len();
                if count > 0 {
                    let selected = scrollbar_value_from_pointer(area, y, count.saturating_sub(1));
                    self.select_metrics_family(selected, event_tx);
                }
            }
            ScrollbarTarget::MetricsSeries => {
                let count = self.ops.metrics.series.len();
                if count > 0 {
                    let selected = scrollbar_value_from_pointer(area, y, count.saturating_sub(1));
                    self.select_metrics_series(selected);
                }
            }
            ScrollbarTarget::ResourceKinds => {
                let count =
                    configuration::ConfigurationKind::for_scope(self.ops.configuration.scope).len();
                if count > 0 {
                    let selected = scrollbar_value_from_pointer(area, y, count.saturating_sub(1));
                    if self.ops.configuration.focus_kind(selected) {
                        self.refresh_configuration(event_tx, false);
                    }
                }
            }
            ScrollbarTarget::ResourceItems => {
                let count = self.ops.configuration.visible_rows().len();
                if count > 0 {
                    let selected = scrollbar_value_from_pointer(area, y, count.saturating_sub(1));
                    self.ops.configuration.focus_row(selected);
                }
            }
            ScrollbarTarget::ResourceDetails => {
                let max = self.ops.configuration.details_max_scroll();
                let scroll = scrollbar_value_from_pointer(area, y, max);
                self.ops.configuration.focus_details();
                self.ops.configuration.set_details_scroll(scroll);
            }
            ScrollbarTarget::Help => {
                let max = self
                    .help_content_height
                    .get()
                    .saturating_sub(self.help_viewport_height.get());
                self.help_scroll = scrollbar_value_from_pointer(area, y, max);
            }
        }
    }

    fn scroll_region_under_pointer(
        &mut self,
        x: u16,
        y: u16,
        amount: usize,
        up: bool,
        event_tx: Option<&TuiEventSender>,
    ) {
        let region = self.geometry.hit_test(x, y);
        if region.is_none() {
            self.scroll_focused_region(amount, up);
            return;
        }
        match region {
            Some(RegionKind::DevViewBody(DevView::BuildDeploy)) => {
                if up {
                    self.scroll_output_up_by(amount);
                    self.mode.push(InteractionMode::TerminalScrollback);
                } else {
                    self.scroll_output_down_by(amount);
                }
            }
            Some(RegionKind::DevViewBody(DevView::Server)) => {
                if up {
                    self.scroll_server_up_by(amount);
                    self.mode.push(InteractionMode::TerminalScrollback);
                } else {
                    self.scroll_server_down_by(amount);
                }
            }
            Some(RegionKind::DevViewBody(DevView::Repl)) => {
                if up {
                    self.repl.run.screen.scroll_up(amount);
                    self.mode.push(InteractionMode::TerminalScrollback);
                } else {
                    self.repl.run.screen.scroll_down(amount);
                }
            }
            Some(RegionKind::OpsDetails) if self.ops_agents_focused() => {
                self.ops.agents.focus = AgentOverviewFocus::Details;
                if up {
                    self.scroll_agent_details_up(amount);
                } else {
                    self.scroll_agent_details_down(amount);
                }
            }
            Some(RegionKind::OpsDetails) if self.ops_oplog_focused() => {
                self.ops.oplog.focus = OplogFocus::Details;
                if up {
                    self.scroll_oplog_details_up(amount);
                } else {
                    self.scroll_oplog_details_down(amount);
                }
            }
            Some(RegionKind::OpsList) if self.ops_oplog_focused() => {
                self.ops.oplog.focus = OplogFocus::List;
                self.move_oplog_selection_by(amount, !up);
            }
            Some(RegionKind::DeploymentKinds)
                if matches!(self.ops.current_route(), OpsRoute::DeploymentRevision(_)) =>
            {
                self.ops.deployments.explorer_focus = DeploymentExplorerFocus::Kinds;
                if let OpsRoute::DeploymentRevision(revision) = self.ops.current_route() {
                    let revision = *revision;
                    for _ in 0..amount {
                        self.ops.deployments.move_explorer_selection(!up, revision);
                    }
                }
            }
            Some(RegionKind::DeploymentEntries)
                if matches!(self.ops.current_route(), OpsRoute::DeploymentRevision(_)) =>
            {
                self.ops.deployments.explorer_focus = DeploymentExplorerFocus::Entries;
                if let OpsRoute::DeploymentRevision(revision) = self.ops.current_route() {
                    let revision = *revision;
                    for _ in 0..amount {
                        self.ops.deployments.move_explorer_selection(!up, revision);
                    }
                }
            }
            Some(RegionKind::DeploymentDetails)
                if matches!(self.ops.current_route(), OpsRoute::DeploymentRevision(_)) =>
            {
                self.ops.deployments.explorer_focus = DeploymentExplorerFocus::Details;
                if up {
                    self.ops.deployments.scroll_up(amount);
                } else {
                    self.ops.deployments.scroll_down(amount);
                }
            }
            Some(RegionKind::OpsList) if self.ops_agents_focused() => {
                self.ops.agents.focus = AgentOverviewFocus::List;
                self.scroll_agent_list(amount, up);
            }
            Some(RegionKind::OpsList)
                if self.active_workspace == Workspace::Ops
                    && matches!(self.ops.current_route(), OpsRoute::Ssh(_)) =>
            {
                if up {
                    self.ops.ssh.scroll_up(amount);
                } else {
                    self.ops.ssh.scroll_down(amount);
                }
            }
            Some(RegionKind::OpsList) if self.ops_document_focused() => {
                if up {
                    self.scroll_agent_details_up(amount);
                } else {
                    self.scroll_agent_details_down(amount);
                }
            }
            Some(RegionKind::OpsList)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments =>
            {
                match self.ops.current_route() {
                    OpsRoute::DeploymentRevision(_) => {
                        if up {
                            self.ops.deployments.scroll_up(amount);
                        } else {
                            self.ops.deployments.scroll_down(amount);
                        }
                    }
                    OpsRoute::DeploymentCompare(_) => {
                        for _ in 0..amount {
                            self.move_deployment_change_selection(!up);
                        }
                    }
                    OpsRoute::Root | OpsRoute::DeploymentHistory => {
                        for _ in 0..amount {
                            self.move_deployment_selection(!up);
                        }
                    }
                    _ => {}
                }
            }
            Some(RegionKind::OpsStream)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Stream =>
            {
                if up {
                    self.ops.stream.scroll_up(amount);
                } else {
                    self.ops.stream.scroll_down(amount);
                }
            }
            Some(RegionKind::MetricsChart)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics =>
            {
                self.move_metrics_chart_cursor(!up)
            }
            Some(RegionKind::MetricsDashboard | RegionKind::MetricsPanel(_))
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics
                    && self.ops.metrics.mode == MetricsMode::Dashboard =>
            {
                for _ in 0..amount {
                    self.move_metrics_selection(!up, event_tx);
                }
            }
            Some(RegionKind::MetricsFamilies)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics =>
            {
                self.ops.metrics.focus = MetricsFocus::Families;
                for _ in 0..amount {
                    self.move_metrics_selection(!up, event_tx);
                }
            }
            Some(RegionKind::MetricsSeries)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics =>
            {
                self.ops.metrics.focus = MetricsFocus::Series;
                for _ in 0..amount {
                    self.move_metrics_selection(!up, event_tx);
                }
            }
            Some(RegionKind::ResourceKinds)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Configuration =>
            {
                self.ops
                    .configuration
                    .focus_kind(self.ops.configuration.selected_kind_index());
                for _ in 0..amount {
                    self.move_configuration_selection(!up, event_tx);
                }
            }
            Some(RegionKind::ResourceItems)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Configuration =>
            {
                self.ops
                    .configuration
                    .focus_row(self.ops.configuration.selected_row_index());
                for _ in 0..amount {
                    self.move_configuration_selection(!up, event_tx);
                }
            }
            Some(RegionKind::ResourceDetails)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Configuration =>
            {
                self.ops.configuration.focus_details();
                self.ops.configuration.scroll_details(amount, !up);
            }
            _ => {}
        }
    }

    fn scroll_focused_region(&mut self, amount: usize, up: bool) {
        if self.dev_panel_focused(DevView::BuildDeploy) {
            if up {
                self.scroll_output_up_by(amount);
            } else {
                self.scroll_output_down_by(amount);
            }
        } else if self.dev_panel_focused(DevView::Server) {
            if up {
                self.scroll_server_up_by(amount);
            } else {
                self.scroll_server_down_by(amount);
            }
        } else if self.dev_panel_focused(DevView::Repl) {
            if up {
                self.repl.run.screen.scroll_up(amount);
            } else {
                self.repl.run.screen.scroll_down(amount);
            }
        } else if self.active_workspace == Workspace::Ops
            && matches!(self.ops.current_route(), OpsRoute::Ssh(_))
        {
            if up {
                self.ops.ssh.scroll_up(amount);
            } else {
                self.ops.ssh.scroll_down(amount);
            }
        } else if self.agent_details_focused() {
            if up {
                self.scroll_agent_details_up(amount);
            } else {
                self.scroll_agent_details_down(amount);
            }
        } else if self.ops_document_focused() {
            if up {
                self.scroll_agent_details_up(amount);
            } else {
                self.scroll_agent_details_down(amount);
            }
        } else if self.oplog_details_focused() {
            if up {
                self.scroll_oplog_details_up(amount);
            } else {
                self.scroll_oplog_details_down(amount);
            }
        } else if self.oplog_list_focused() {
            self.move_oplog_selection_by(amount, !up);
        } else if self.active_workspace == Workspace::Ops
            && self.ops.active_destination() == OpsDestination::Stream
        {
            if up {
                self.ops.stream.scroll_up(amount);
            } else {
                self.ops.stream.scroll_down(amount);
            }
        }
    }

    fn click_region(&mut self, x: u16, y: u16, event_tx: Option<&TuiEventSender>) {
        let hit = self.geometry.hit_test(x, y);
        self.click_hit(hit, x, y, event_tx);
    }

    fn click_region_below_splits(&mut self, x: u16, y: u16, event_tx: Option<&TuiEventSender>) {
        let hit = self.geometry.hit_test_below_splits(x, y);
        self.click_hit(hit, x, y, event_tx);
    }

    fn click_hit(
        &mut self,
        hit: Option<RegionKind>,
        x: u16,
        y: u16,
        event_tx: Option<&TuiEventSender>,
    ) {
        if self.mode == InteractionMode::Palette {
            match hit {
                Some(RegionKind::PaletteAll) => self.set_palette_scope(PaletteScope::All),
                Some(RegionKind::PaletteContext) => self.set_palette_scope(PaletteScope::Context),
                _ => {}
            }
            return;
        }
        if self.mode == InteractionMode::QuitBlocked {
            match hit {
                Some(RegionKind::QuitReturn) => {
                    self.quit_choice = QuitChoice::Return;
                    self.close_transient_mode();
                }
                Some(RegionKind::QuitForce) => {
                    self.quit_choice = QuitChoice::ForceQuit;
                    self.should_quit = true;
                }
                _ => {}
            }
            return;
        }
        match hit {
            Some(RegionKind::OpsControl { group, choice }) => {
                self.activate_ops_control(group, choice, event_tx)
            }
            Some(RegionKind::OpsLink(destination)) => {
                self.open_related_destination(destination, event_tx)
            }
            Some(RegionKind::OpsBreadcrumb { destination, depth }) => {
                self.navigate_ops_breadcrumb(destination, depth, event_tx)
            }
            Some(RegionKind::AgentSsh) => self.open_agent_ssh(event_tx),
            Some(RegionKind::AgentSshInput) if self.ops.ssh.status == SshStatus::Ready => {
                self.mode.replace(InteractionMode::SshInput)
            }
            Some(RegionKind::OpsTab(destination)) => {
                self.restore_default_mode();
                self.select_ops_destination(destination, event_tx);
            }
            Some(RegionKind::Workspace(Workspace::Ops)) => {
                self.restore_default_mode();
                self.open_ops_workspace(event_tx);
            }
            Some(RegionKind::Workspace(workspace)) => {
                self.restore_default_mode();
                self.active_workspace = workspace;
            }
            Some(RegionKind::DevSessionStatus(view)) => {
                self.toggle_dev_session_status(view);
            }
            Some(RegionKind::DevViewTitle(view)) => {
                self.active_workspace = Workspace::Dev;
                self.dev_focus = view;
                self.mode.replace(InteractionMode::Normal);
            }
            Some(RegionKind::DevViewBody(view)) => {
                self.active_workspace = Workspace::Dev;
                self.dev_focus = view;
                if self.focused_terminal_is_running() {
                    self.enter_terminal_input();
                } else {
                    self.mode.replace(InteractionMode::Normal);
                }
            }
            Some(RegionKind::OpsList) if self.ops_agents_focused() => {
                self.ops.agents.focus = AgentOverviewFocus::List;
                self.select_agent_at_row(y);
            }
            Some(RegionKind::OpsList) if self.ops_oplog_focused() => {
                self.ops.oplog.focus = OplogFocus::List;
                self.select_oplog_at_row(y);
            }
            Some(RegionKind::OplogMap) if self.ops_oplog_focused() => {
                if let Some(area) = self.geometry.region(RegionKind::OplogMap) {
                    let count = self.oplog_visible_len();
                    if count > 0 {
                        let prefix_width =
                            (UnicodeWidthStr::width("loaded map ") as u16).min(area.width);
                        let map_x = area.x.saturating_add(prefix_width);
                        let map_width = area.width.saturating_sub(prefix_width).max(1);
                        let offset = x.saturating_sub(map_x) as usize;
                        self.ops.oplog.selected = offset
                            .saturating_mul(count.saturating_sub(1))
                            .checked_div(map_width.saturating_sub(1).max(1) as usize)
                            .unwrap_or(0)
                            .min(count.saturating_sub(1));
                        self.ops.oplog.focus = OplogFocus::List;
                        self.ops.oplog.details_scroll = 0;
                        self.ops.oplog.reveal_selection(count);
                    }
                }
            }
            Some(RegionKind::OpsList)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Deployments =>
            {
                self.select_deployment_at_row(y)
            }
            Some(RegionKind::DeploymentKinds) => {
                if let Some(area) = self.geometry.region(RegionKind::DeploymentKinds) {
                    self.ops.deployments.selected_kind = y
                        .saturating_sub(area.y)
                        .saturating_add(self.ops.deployments.kind_first_visible.get() as u16)
                        .min(deployments::DeploymentEntityKind::ALL.len() as u16 - 1)
                        as usize;
                    self.ops.deployments.selected_entity = 0;
                    self.ops.deployments.entity_first_visible.set(0);
                    self.ops.deployments.scroll = 0;
                    self.ops.deployments.explorer_focus = DeploymentExplorerFocus::Kinds;
                }
            }
            Some(RegionKind::DeploymentEntries) => {
                if let OpsRoute::DeploymentRevision(revision) = self.ops.current_route()
                    && let Some(area) = self.geometry.region(RegionKind::DeploymentEntries)
                {
                    let count = self.ops.deployments.entities_for(*revision).count();
                    self.ops.deployments.selected_entity = (y
                        .saturating_sub(area.y)
                        .saturating_add(self.ops.deployments.entity_first_visible.get() as u16)
                        as usize)
                        .min(count.saturating_sub(1));
                    self.ops.deployments.scroll = 0;
                    self.ops.deployments.explorer_focus = DeploymentExplorerFocus::Entries;
                }
            }
            Some(RegionKind::DeploymentDetails) => {
                self.ops.deployments.explorer_focus = DeploymentExplorerFocus::Details
            }
            Some(RegionKind::OpsDetails) if self.ops_agents_focused() => {
                self.ops.agents.focus = AgentOverviewFocus::Details
            }
            Some(RegionKind::OpsDetails) if self.ops_oplog_focused() => {
                self.ops.oplog.focus = OplogFocus::Details
            }
            Some(RegionKind::MetricsFamilies)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics =>
            {
                self.select_metrics_family_at(y, event_tx)
            }
            Some(RegionKind::MetricsSeries)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics =>
            {
                self.select_metrics_series_at(y)
            }
            Some(RegionKind::MetricsSeriesToggle(index))
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics =>
            {
                self.select_metrics_series(index);
                self.toggle_metrics_series(event_tx);
            }
            Some(RegionKind::ResourceKinds)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Configuration =>
            {
                self.select_configuration_kind_at(y, event_tx)
            }
            Some(RegionKind::ResourceItems)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Configuration =>
            {
                self.select_configuration_row_at(y)
            }
            Some(RegionKind::ResourceDetails)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Configuration =>
            {
                self.ops.configuration.focus_details()
            }
            Some(RegionKind::OverviewItem(index))
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Overview
                    && matches!(self.ops.current_route(), OpsRoute::Root) =>
            {
                let issues = self.overview_issues();
                let result = self
                    .ops
                    .handle_overview_input(OverviewInput::SelectItem(index), &issues);
                self.apply_overview_input_result(result, event_tx);
            }
            Some(RegionKind::OverviewIssue(index))
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Overview
                    && matches!(self.ops.current_route(), OpsRoute::OverviewIssues) =>
            {
                let issues = self.overview_issues();
                let result = self
                    .ops
                    .handle_overview_input(OverviewInput::SelectIssue(index), &issues);
                self.apply_overview_input_result(result, event_tx);
            }
            Some(RegionKind::MetricsChart)
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics =>
            {
                self.select_metrics_chart_at(x)
            }
            Some(RegionKind::MetricsPanel(index))
                if self.active_workspace == Workspace::Ops
                    && self.ops.active_destination() == OpsDestination::Metrics =>
            {
                self.ops.metrics.selected_panel = index;
                self.open_selected_metric_panel();
            }
            Some(RegionKind::ContextPickerRow(index)) => {
                self.context_switcher.selected = index;
                self.select_context_picker_row(event_tx);
            }
            Some(RegionKind::ContextConfirm) => self.confirm_context_switch(event_tx),
            Some(RegionKind::ContextCancel) => {
                self.context_switcher.pending_action = None;
                self.context_switcher.waiting_for_dev_stop = false;
                self.mode.replace(InteractionMode::ContextPicker);
            }
            _ => {}
        }
    }

    fn drag_target_at(&self, x: u16, y: u16) -> Option<DragTarget> {
        self.geometry
            .hit_test(x, y)
            .and_then(|region| match region {
                RegionKind::DevPrimarySplit => Some(DragTarget::DevPrimary),
                RegionKind::DevSecondarySplit => Some(DragTarget::DevSecondary),
                RegionKind::OpsDetailsSplit => Some(DragTarget::OpsDetails),
                _ => None,
            })
    }

    fn drag_layout(&mut self, x: u16, y: u16) {
        let Some(target) = self.layout.dragging else {
            return;
        };
        let Some(snapshot) = self.geometry.snapshot() else {
            return;
        };
        match target {
            DragTarget::DevPrimary => {
                let ratio = layout::dev_primary_ratio_from_pointer(
                    snapshot.workspace_body,
                    self.layout.dev_placement,
                    x,
                    y,
                );
                self.layout.dev_primary_ratio = layout::clamp_dev_primary_ratio(
                    snapshot.workspace_body,
                    self.layout.dev_placement,
                    ratio,
                );
            }
            DragTarget::DevSecondary => {
                let ratio = layout::dev_secondary_ratio_from_pointer(
                    snapshot.workspace_body,
                    self.layout.dev_placement,
                    x,
                    y,
                );
                self.layout.dev_secondary_ratio = layout::clamp_dev_secondary_ratio(
                    snapshot.workspace_body,
                    self.layout.dev_placement,
                    ratio,
                );
            }
            DragTarget::OpsDetails => {
                let area = self
                    .ops_details_layout_area()
                    .unwrap_or(snapshot.workspace_body);
                let layout_id = self.ops_layout_id();
                let pane_layout = self.layout.ops_panes(layout_id);
                let ratio =
                    layout::ops_details_ratio_from_pointer(area, pane_layout.placement, x, y);
                self.layout.ops_panes_mut(layout_id).primary_ratio =
                    layout::clamp_ops_details_ratio(area, pane_layout.placement, ratio);
            }
        }
    }

    fn select_agent_at_row(&mut self, y: u16) {
        let Some(list_area) = self.geometry.region(RegionKind::OpsList) else {
            return;
        };
        let filtered = self.filtered_agents();
        if filtered.is_empty() {
            return;
        }
        let query_rows = CollectionQueryBar {
            dataset: &self.ops.agents.dataset_label(),
            mode: self.ops.agents.mode.label(),
            scope: self.ops.agents.query_scope.label(),
            query: &self.ops.agents.query,
            matched: filtered.len(),
            loaded: self.ops.agents.agents.len(),
            more_available: self.ops.agents.has_more(),
            editing: self.mode == InteractionMode::AgentFilter,
        }
        .height();
        let notice_rows = u16::from(self.ops.agents.last_error.is_some() && !filtered.is_empty());
        let data_y = list_area
            .y
            .saturating_add(query_rows)
            .saturating_add(notice_rows)
            .saturating_add(1);
        if y < data_y {
            return;
        }
        let owned_rows = filtered
            .iter()
            .map(|agent| agents::table_row(agent))
            .collect::<Vec<_>>();
        let row_cells = owned_rows
            .iter()
            .map(|row| row.iter().map(String::as_str).collect::<Vec<_>>())
            .collect::<Vec<_>>();
        let rows = row_cells.iter().map(Vec::as_slice).collect::<Vec<_>>();
        let mut table_state = self.ops.agents.table.clone();
        table_state.selected = self
            .ops
            .agents
            .selected
            .min(filtered.len().saturating_sub(1));
        let table = PaneTable {
            columns: &AGENT_COLUMNS,
            rows: &rows,
            state: &table_state,
            cell_tones: None,
            rich_cells: None,
            row_markers: None,
            first_row_index: 0,
        };
        let table_height = list_area.height.saturating_sub(query_rows + notice_rows);
        let window = table.window_from(table_height, self.ops.agents.table_first_visible_row.get());
        let visual_line = y.saturating_sub(data_y) as usize;
        let Some(selected) = table.row_at_visual_line(window.start_row, visual_line) else {
            return;
        };
        self.ops.agents.selected = selected;
        self.ops.agents.table.selected = self.ops.agents.selected;
        self.ops.agents.details_scroll = 0;
    }

    fn select_oplog_at_row(&mut self, y: u16) {
        let Some(area) = self.geometry.region(RegionKind::OpsList) else {
            return;
        };
        let data_y = area.y.saturating_add(area.height.min(1));
        if y < data_y {
            return;
        }
        let index = self
            .ops
            .oplog
            .list_first_visible
            .get()
            .saturating_add(y.saturating_sub(data_y) as usize);
        if index < self.oplog_visible_len() {
            self.ops.oplog.selected = index;
            self.ops.oplog.details_scroll = 0;
        }
    }

    fn select_metrics_family_at(&mut self, y: u16, event_tx: Option<&TuiEventSender>) {
        let Some(area) = self.geometry.region(RegionKind::MetricsFamilies) else {
            return;
        };
        let index = self
            .ops
            .metrics
            .families_first_visible
            .get()
            .saturating_add(y.saturating_sub(area.y) as usize);
        if index >= self.ops.metrics.families.len() {
            return;
        }
        self.select_metrics_family(index, event_tx);
    }

    fn select_metrics_series_at(&mut self, y: u16) {
        let Some(area) = self.geometry.region(RegionKind::MetricsSeries) else {
            return;
        };
        let index = self
            .ops
            .metrics
            .series_first_visible
            .get()
            .saturating_add(y.saturating_sub(area.y) as usize);
        if index >= self.ops.metrics.series.len() {
            return;
        }
        self.select_metrics_series(index);
    }

    fn select_configuration_kind_at(&mut self, y: u16, event_tx: Option<&TuiEventSender>) {
        let Some(area) = self.geometry.region(RegionKind::ResourceKinds) else {
            return;
        };
        let index = self
            .ops
            .configuration
            .kind_first_visible()
            .saturating_add(y.saturating_sub(area.y) as usize);
        if index >= configuration::ConfigurationKind::for_scope(self.ops.configuration.scope).len()
        {
            return;
        }
        if self.ops.configuration.focus_kind(index) {
            self.refresh_configuration(event_tx, false);
        }
    }

    fn select_configuration_row_at(&mut self, y: u16) {
        let Some(area) = self.geometry.region(RegionKind::ResourceItems) else {
            return;
        };
        let index = self
            .ops
            .configuration
            .row_first_visible()
            .saturating_add(y.saturating_sub(area.y) as usize);
        if index >= self.ops.configuration.visible_rows().len() {
            return;
        }
        self.ops.configuration.focus_row(index);
    }

    fn select_deployment_at_row(&mut self, y: u16) {
        let Some(area) = self.geometry.region(RegionKind::OpsList) else {
            return;
        };
        let data_y = area.y.saturating_add(1);
        if y < data_y {
            return;
        }
        let index = self
            .ops
            .deployments
            .table_first_visible
            .get()
            .saturating_add(y.saturating_sub(data_y) as usize);
        match self.ops.current_route() {
            OpsRoute::Root => {
                if index < self.ops.deployments.history.len().min(RECENT_LIMIT) {
                    self.ops.deployments.selected = index;
                }
            }
            OpsRoute::DeploymentHistory => {
                if index < self.ops.deployments.history.len() {
                    self.ops.deployments.selected = index;
                }
            }
            OpsRoute::DeploymentCompare(route) => {
                let count = self
                    .ops
                    .deployments
                    .changes(route.base_revision, route.target_revision)
                    .map_or(0, |changes| changes.len());
                if index < count {
                    self.ops.deployments.selected_change = index;
                }
            }
            _ => {}
        }
    }

    fn execute_action(&mut self, action: ActionId, event_tx: Option<&TuiEventSender>) {
        match action {
            ActionId::SelectDev => {
                self.close_palette();
                self.active_workspace = Workspace::Dev;
            }
            ActionId::SelectOps => {
                self.close_palette();
                self.open_ops_workspace(event_tx);
            }
            ActionId::Plan => {
                self.close_palette();
                self.open_command_form(CommandKind::Plan);
            }
            ActionId::Build => {
                self.close_palette();
                self.open_command_form(CommandKind::Build);
            }
            ActionId::Deploy => {
                self.close_palette();
                self.open_command_form(CommandKind::Deploy);
            }
            ActionId::Clean => {
                self.close_palette();
                self.open_command_form(CommandKind::Clean);
            }
            ActionId::SelectDevBuildDeploy => {
                self.close_palette();
                self.open_dev_workspace(DevView::BuildDeploy);
            }
            ActionId::SelectDevServer => {
                self.close_palette();
                self.open_dev_workspace(DevView::Server);
            }
            ActionId::SelectDevRepl => {
                self.close_palette();
                self.open_dev_workspace(DevView::Repl);
            }
            ActionId::StartServer => {
                self.close_palette();
                self.open_server_form(false, false);
            }
            ActionId::StopServer | ActionId::ForceStopServer => {
                self.close_palette();
                self.stop_server();
            }
            ActionId::RestartServer => {
                self.close_palette();
                self.open_server_form(true, false);
            }
            ActionId::FlipPanePlacement => {
                self.layout.dev_placement = self.layout.dev_placement.flipped();
                self.close_palette();
            }
            ActionId::ToggleBuildDeployView => {
                self.toggle_dev_view(DevView::BuildDeploy);
                self.close_palette();
            }
            ActionId::ToggleServerView => {
                self.toggle_dev_view(DevView::Server);
                self.close_palette();
            }
            ActionId::ToggleReplView => {
                self.toggle_dev_view(DevView::Repl);
                self.close_palette();
            }
            ActionId::MoveCurrentDevViewToMain => {
                self.make_focused_dev_view_primary();
                self.close_palette();
            }
            ActionId::RefreshAgents => {
                self.close_palette();
                self.refresh_agents(event_tx);
            }
            ActionId::OpenAgentDatasetFilter => {
                self.close_palette();
                self.open_agent_dataset_filter();
            }
            ActionId::OpenAgentColumns => {
                self.close_palette();
                self.ops.agents.column_chooser =
                    Some(ColumnChooserState::new(&self.ops.agents.table));
                self.mode.replace(InteractionMode::AgentColumns);
            }
            ActionId::IncludeAgentMatches => {
                self.include_filtered_agents();
                self.close_palette();
            }
            ActionId::ExcludeAgentMatches => {
                self.exclude_filtered_agents();
                self.close_palette();
            }
            ActionId::LoadMoreAgents => {
                self.close_palette();
                self.load_more_agents(event_tx);
            }
            ActionId::OpenContextPicker => {
                self.palette.reset();
                self.open_context_picker();
            }
            ActionId::ToggleAgentAutoRefresh => {
                self.toggle_agent_auto_refresh(event_tx);
                self.close_palette();
            }
            ActionId::ToggleAgentDetails => {
                self.toggle_agent_details();
                self.close_palette();
            }
            ActionId::ToggleAgentStream => {
                self.close_palette();
                self.toggle_stream_session(event_tx);
            }
            ActionId::OpenAgentScopeInOplog => {
                self.close_palette();
                self.open_agent_scope_in_oplog(event_tx);
            }
            ActionId::OpenAgentScopeInMetrics => {
                self.close_palette();
                self.open_agent_scope_in_metrics(event_tx);
            }
            ActionId::OpenAgentSsh => {
                self.close_palette();
                self.open_agent_ssh(event_tx);
            }
            ActionId::UseEnvironmentMetricsScope => {
                self.close_palette();
                self.use_environment_metrics_scope(event_tx);
            }
            ActionId::CycleAgentMode => {
                self.cycle_agent_mode(event_tx);
                self.close_palette();
            }
            ActionId::NextOpsDestination => {
                self.ops.select_next();
                self.refresh_active_ops_destination(event_tx);
                self.close_palette();
            }
            ActionId::PreviousOpsDestination => {
                self.ops.select_previous();
                self.refresh_active_ops_destination(event_tx);
                self.close_palette();
            }
            ActionId::CycleAgentFindScope => {
                self.ops.agents.query_scope = self.ops.agents.query_scope.next();
                self.ops.agents.reset_selection();
                self.close_palette();
            }
            ActionId::SelectOpsOverview => {
                self.close_palette();
                self.select_ops_destination(OpsDestination::Overview, event_tx);
            }
            ActionId::SelectOpsAgents => {
                self.close_palette();
                self.select_ops_destination(OpsDestination::Agents, event_tx);
            }
            ActionId::SelectOpsOplog => {
                self.close_palette();
                self.select_ops_destination(OpsDestination::Oplog, event_tx);
            }
            ActionId::SelectOpsStream => {
                self.close_palette();
                self.select_ops_destination(OpsDestination::Stream, event_tx);
            }
            ActionId::SelectOpsMetrics => {
                self.close_palette();
                self.select_ops_destination(OpsDestination::Metrics, event_tx);
            }
            ActionId::SelectOpsDeployments => {
                self.close_palette();
                self.select_ops_destination(OpsDestination::Deployments, event_tx);
            }
            ActionId::SelectOpsConfiguration => {
                self.close_palette();
                self.select_ops_destination(OpsDestination::Configuration, event_tx);
            }
            ActionId::StartRepl => {
                self.close_palette();
                self.open_repl_form(false);
            }
            ActionId::StopRepl | ActionId::ForceStopRepl => {
                self.close_palette();
                self.stop_repl();
            }
            ActionId::RestartRepl => {
                self.close_palette();
                self.open_repl_form(true);
            }
            ActionId::OpenPalette => {
                self.open_palette(self.palette.scope);
            }
            ActionId::ShowHelp => {
                self.palette.reset();
                self.open_help();
            }
            ActionId::Quit => {
                self.close_palette();
                self.request_quit();
            }
        }
    }

    fn execute_palette_action(&mut self, action_id: ActionId, event_tx: Option<&TuiEventSender>) {
        let metadata = action(action_id);

        if self.action_availability(metadata).is_unavailable() {
            return;
        }

        self.execute_action(action_id, event_tx);
    }

    fn action_availability(&self, action: &ActionDefinition) -> ActionAvailability {
        match action.id {
            ActionId::Plan | ActionId::Build | ActionId::Deploy | ActionId::Clean
                if let Err(reason) = self
                    .selected_target
                    .context
                    .capability(DevView::BuildDeploy) =>
            {
                ActionAvailability::Unavailable(reason)
            }
            ActionId::StartRepl | ActionId::RestartRepl
                if let Err(reason) = self.selected_target.context.capability(DevView::Repl) =>
            {
                ActionAvailability::Unavailable(reason)
            }
            ActionId::Plan | ActionId::Build | ActionId::Deploy | ActionId::Clean
                if self.command_is_running() =>
            {
                ActionAvailability::Unavailable("command already running")
            }
            ActionId::RefreshAgents | ActionId::LoadMoreAgents
                if self.ops.agents.refresh_running =>
            {
                ActionAvailability::Unavailable("refresh already running")
            }
            ActionId::RefreshAgents | ActionId::LoadMoreAgents
                if self.context_executor.is_none() =>
            {
                ActionAvailability::Unavailable("context executor unavailable")
            }
            ActionId::LoadMoreAgents if !self.ops.agents.has_more() => {
                ActionAvailability::Unavailable("no additional agent batch")
            }
            ActionId::IncludeAgentMatches | ActionId::ExcludeAgentMatches
                if self.filtered_agents().is_empty() =>
            {
                ActionAvailability::Unavailable("no loaded agents match")
            }
            ActionId::ToggleAgentStream if self.stream_target_candidate().is_none() => {
                ActionAvailability::Unavailable("select one exact Agent")
            }
            ActionId::OpenAgentSsh if self.stream_target_candidate().is_none() => {
                ActionAvailability::Unavailable("select one exact Agent")
            }
            ActionId::OpenAgentSsh
                if matches!(
                    self.ops.ssh.status,
                    SshStatus::Connecting | SshStatus::Running
                ) && self.stream_target_candidate().as_ref() != self.ops.ssh.target.as_ref() =>
            {
                ActionAvailability::Unavailable("another Agent SSH command is active")
            }
            ActionId::OpenAgentScopeInOplog | ActionId::OpenAgentScopeInMetrics
                if self.agent_handoff_scope().is_empty() =>
            {
                ActionAvailability::Unavailable("select or include at least one Agent")
            }
            ActionId::OpenAgentScopeInOplog | ActionId::OpenAgentScopeInMetrics
                if self.agent_handoff_scope().len() > oplog::HARD_AGENT_LIMIT =>
            {
                ActionAvailability::Unavailable("include at most 20 Agents")
            }
            ActionId::OpenContextPicker if self.context_switch_busy() => {
                ActionAvailability::Unavailable("context switch already running")
            }
            ActionId::StartServer
            | ActionId::StopServer
            | ActionId::ForceStopServer
            | ActionId::RestartServer
                if !self.server.available
                    || self
                        .selected_target
                        .context
                        .capability(DevView::Server)
                        .is_err() =>
            {
                ActionAvailability::Unavailable("requires an available local server target")
            }
            ActionId::ToggleBuildDeployView
                if self.dev_view_visible(DevView::BuildDeploy)
                    && self.layout.visible_dev_views(self.dev_primary).len() == 1 =>
            {
                ActionAvailability::Unavailable("at least one Dev view must remain visible")
            }
            ActionId::ToggleServerView
                if self.dev_view_visible(DevView::Server)
                    && self.layout.visible_dev_views(self.dev_primary).len() == 1 =>
            {
                ActionAvailability::Unavailable("at least one Dev view must remain visible")
            }
            ActionId::ToggleReplView
                if self.dev_view_visible(DevView::Repl)
                    && self.layout.visible_dev_views(self.dev_primary).len() == 1 =>
            {
                ActionAvailability::Unavailable("at least one Dev view must remain visible")
            }
            ActionId::MoveCurrentDevViewToMain if self.dev_focus == self.dev_primary => {
                ActionAvailability::Unavailable("focused view is already main")
            }
            ActionId::ForceStopServer
                if !force_stop_available(self.server.run.stop_requested_at) =>
            {
                ActionAvailability::Unavailable("available five seconds after stop is requested")
            }
            ActionId::ForceStopRepl if !force_stop_available(self.repl.run.stop_requested_at) => {
                ActionAvailability::Unavailable("available five seconds after stop is requested")
            }
            _ => ActionAvailability::Available,
        }
    }

    fn open_palette(&mut self, scope: PaletteScope) {
        match self.mode.current() {
            InteractionMode::Palette => {}
            InteractionMode::Leader => {
                self.palette.reset();
                self.mode.replace(InteractionMode::Palette);
            }
            _ => {
                self.palette.reset();
                self.mode.push(InteractionMode::Palette);
            }
        }
        self.set_palette_scope(scope);
    }

    fn set_palette_scope(&mut self, scope: PaletteScope) {
        self.palette.scope = scope;
        self.palette.selected = 0;
    }

    fn open_jobs_palette(&mut self) {
        self.selected_job = 0;
        self.open_transient_mode(InteractionMode::Jobs);
    }

    fn filtered_actions(&self) -> Vec<ActionDefinition> {
        filtered_actions(&self.palette.query, self.palette.scope, self)
    }

    fn palette_matches(&self) -> Vec<PaletteMatch> {
        ranked_palette_actions(&self.palette.query, self.palette.scope, self)
    }

    fn open_leader(&mut self) {
        self.leader.group = None;
        self.mode.push(InteractionMode::Leader);
    }

    fn close_leader(&mut self) {
        let fallback = self.default_mode();
        self.mode.pop_or(fallback);
        self.normalize_mode();
        self.leader.group = None;
    }

    fn open_context_picker(&mut self) {
        self.context_switcher.last_error = None;
        self.context_switcher.clamp_selection();
        self.open_transient_mode(InteractionMode::ContextPicker);
    }

    fn close_palette(&mut self) {
        self.palette.reset();
        let fallback = self.default_mode();
        self.mode.pop_or(fallback);
        self.normalize_mode();
    }

    fn default_mode(&self) -> InteractionMode {
        InteractionMode::Normal
    }

    fn focused_nested_cli_target(&self) -> Option<NestedCliTarget> {
        if self.active_workspace != Workspace::Dev {
            return None;
        }
        match self.dev_focus {
            DevView::BuildDeploy if self.command_is_running() => Some(NestedCliTarget::Command),
            DevView::Server if self.server.run.is_running() => Some(NestedCliTarget::Server),
            DevView::Repl if self.repl.is_running() => Some(NestedCliTarget::Repl),
            _ => None,
        }
    }

    fn focused_terminal_is_running(&self) -> bool {
        self.focused_nested_cli_target().is_some()
    }

    fn terminal_input_owns(&self, target: NestedCliTarget) -> bool {
        self.mode == InteractionMode::TerminalInput
            && self.focused_nested_cli_target() == Some(target)
    }

    fn enter_terminal_input(&mut self) {
        if self.focused_terminal_is_running() {
            self.scroll_terminal_bottom();
            self.mode.replace(InteractionMode::TerminalInput);
        }
    }

    fn restore_default_mode(&mut self) {
        let mode = self.default_mode();
        self.mode.reset(mode);
    }

    fn open_transient_mode(&mut self, mode: InteractionMode) {
        match self.mode.current() {
            InteractionMode::Leader | InteractionMode::Palette => self.mode.replace(mode),
            _ => self.mode.push(mode),
        }
    }

    fn close_transient_mode(&mut self) {
        let fallback = self.default_mode();
        self.mode.pop_or(fallback);
        self.normalize_mode();
    }

    fn normalize_mode(&mut self) {
        let valid = match self.mode.current() {
            InteractionMode::CommandForm => self.command_form.is_some(),
            InteractionMode::SessionForm => self.session_form.is_some(),
            InteractionMode::MetricsRange => self.metrics_range_form.is_some(),
            _ => true,
        };
        if !valid {
            self.restore_default_mode();
        }
    }

    fn next_workspace(&mut self) {
        self.active_workspace =
            Workspace::from_index((self.active_workspace.index() + 1) % Workspace::ALL.len());
    }

    fn previous_workspace(&mut self) {
        self.active_workspace = Workspace::from_index(
            (self.active_workspace.index() + Workspace::ALL.len() - 1) % Workspace::ALL.len(),
        );
    }

    fn focus_next_pane(&mut self) {
        match self.active_workspace {
            Workspace::Dev => {
                let visible = self.layout.visible_dev_views(self.dev_primary);
                let current = visible
                    .iter()
                    .position(|view| *view == self.dev_focus)
                    .unwrap_or(0);
                self.dev_focus = visible[(current + 1) % visible.len()];
            }
            Workspace::Ops
                if self.ops.active_destination() == OpsDestination::Metrics
                    && matches!(self.ops.current_route(), OpsRoute::Root)
                    && self.ops.metrics.mode == MetricsMode::Explore =>
            {
                self.ops.metrics.focus = self.ops.metrics.focus.next()
            }
            Workspace::Ops if self.ops.active_destination() == OpsDestination::Configuration => {
                self.ops.configuration.cycle_focus(true)
            }
            Workspace::Ops
                if self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(self.ops.current_route(), OpsRoute::DeploymentRevision(_)) =>
            {
                self.ops.deployments.explorer_focus = self.ops.deployments.explorer_focus.next()
            }
            Workspace::Ops => self.cycle_ops_pane_focus(),
        }
    }

    fn focus_previous_pane(&mut self) {
        match self.active_workspace {
            Workspace::Dev => {
                let visible = self.layout.visible_dev_views(self.dev_primary);
                let current = visible
                    .iter()
                    .position(|view| *view == self.dev_focus)
                    .unwrap_or(0);
                self.dev_focus = visible[(current + visible.len() - 1) % visible.len()];
            }
            Workspace::Ops
                if self.ops.active_destination() == OpsDestination::Metrics
                    && matches!(self.ops.current_route(), OpsRoute::Root)
                    && self.ops.metrics.mode == MetricsMode::Explore =>
            {
                self.ops.metrics.focus = self.ops.metrics.focus.previous()
            }
            Workspace::Ops if self.ops.active_destination() == OpsDestination::Configuration => {
                self.ops.configuration.cycle_focus(false)
            }
            Workspace::Ops
                if self.ops.active_destination() == OpsDestination::Deployments
                    && matches!(self.ops.current_route(), OpsRoute::DeploymentRevision(_)) =>
            {
                self.ops.deployments.explorer_focus = self.ops.deployments.explorer_focus.previous()
            }
            Workspace::Ops => self.cycle_ops_pane_focus(),
        }
    }

    fn open_selected_agent_actions(&mut self) {
        let identity = self
            .filtered_agents()
            .get(self.ops.agents.selected)
            .map(|agent| agent.identity());
        if let Some(identity) = identity {
            self.agent_actions = Some(AgentActionsState {
                identity,
                selected: 0,
            });
            self.mode.push(InteractionMode::AgentActions);
        }
    }

    fn handle_agent_actions_key(&mut self, key: KeyEvent, event_tx: Option<&TuiEventSender>) {
        let Some(actions) = self.agent_actions.as_mut() else {
            self.close_transient_mode();
            return;
        };
        match key.code {
            KeyCode::Esc => {
                self.agent_actions = None;
                self.close_transient_mode();
            }
            KeyCode::Up | KeyCode::BackTab => {
                actions.selected =
                    (actions.selected + AgentAction::ALL.len() - 1) % AgentAction::ALL.len();
            }
            KeyCode::Down | KeyCode::Tab => {
                actions.selected = (actions.selected + 1) % AgentAction::ALL.len();
            }
            KeyCode::Enter => {
                let action = AgentAction::ALL[actions.selected];
                let identity = actions.identity.clone();
                self.agent_actions = None;
                self.close_transient_mode();
                match action {
                    AgentAction::Details => {
                        self.ops.open_agent(identity);
                        self.ops.agents.details_scroll = 0;
                    }
                    AgentAction::Oplog => self.open_scope_in_oplog(vec![identity], event_tx),
                    AgentAction::Metrics => self.open_scope_in_metrics(vec![identity], event_tx),
                    AgentAction::Stream => {
                        self.active_workspace = Workspace::Ops;
                        self.ops.open_stream(identity);
                    }
                    AgentAction::Ssh => {
                        self.ops.open_agent(identity.clone());
                        self.open_agent_ssh(event_tx);
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_layout_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => {
                self.save_preferences();
                self.close_leader();
            }
            KeyCode::Tab => self.focus_next_pane(),
            KeyCode::BackTab => self.focus_previous_pane(),
            KeyCode::Char('f') => match self.active_workspace {
                Workspace::Dev => self.layout.dev_placement = self.layout.dev_placement.flipped(),
                Workspace::Ops => {
                    let layout_id = self.ops_layout_id();
                    let placement = self.layout.ops_panes(layout_id).placement;
                    self.layout.ops_panes_mut(layout_id).placement = placement.flipped();
                }
            },
            KeyCode::Char('b') if self.active_workspace == Workspace::Dev => {
                self.toggle_dev_view(DevView::BuildDeploy);
            }
            KeyCode::Char('s') if self.active_workspace == Workspace::Dev => {
                self.toggle_dev_view(DevView::Server);
            }
            KeyCode::Char('r') if self.active_workspace == Workspace::Dev => {
                self.toggle_dev_view(DevView::Repl);
            }
            KeyCode::Char('m') if self.active_workspace == Workspace::Dev => {
                self.make_focused_dev_view_primary()
            }
            KeyCode::Char('m') if self.active_workspace == Workspace::Ops => {
                self.make_focused_ops_pane_primary()
            }
            KeyCode::Char('d') if self.active_workspace == Workspace::Ops => {
                match self.ops.active_destination() {
                    OpsDestination::Agents => self.toggle_agent_details(),
                    OpsDestination::Oplog => self.toggle_oplog_details(),
                    _ => {}
                }
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down => {
                let cells = if key.modifiers.contains(KeyModifiers::SHIFT) {
                    5
                } else {
                    1
                };
                self.move_layout_divider(key.code, cells);
            }
            _ => {}
        }
    }

    fn handle_jobs_key(&mut self, key: KeyEvent) {
        let count = self.job_count();
        match key.code {
            KeyCode::Esc => self.close_transient_mode(),
            KeyCode::Up => self.selected_job = self.selected_job.saturating_sub(1),
            KeyCode::Down => {
                self.selected_job = self
                    .selected_job
                    .saturating_add(1)
                    .min(count.saturating_sub(1))
            }
            KeyCode::Enter if count > 0 => {
                self.open_dev_workspace(DevView::BuildDeploy);
                self.close_transient_mode();
            }
            _ => {}
        }
    }

    fn handle_quit_blocked_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.close_transient_mode(),
            KeyCode::Left | KeyCode::BackTab => self.quit_choice = self.quit_choice.previous(),
            KeyCode::Right | KeyCode::Tab => self.quit_choice = self.quit_choice.next(),
            KeyCode::Enter => match self.quit_choice {
                QuitChoice::Return => self.close_transient_mode(),
                QuitChoice::ForceQuit => self.should_quit = true,
            },
            _ => {}
        }
    }

    fn request_quit(&mut self) {
        if self.has_active_work() {
            self.quit_choice = QuitChoice::Return;
            self.mode.push(InteractionMode::QuitBlocked);
        } else {
            self.should_quit = true;
        }
    }

    fn has_active_work(&self) -> bool {
        self.command_is_running()
            || self.server.run.is_running()
            || self.repl.is_running()
            || matches!(
                self.ops.ssh.status,
                SshStatus::Connecting | SshStatus::Running
            )
    }

    fn job_count(&self) -> usize {
        usize::from(self.command_run.is_some()) + self.completed_jobs.len()
    }

    fn dev_view_visible(&self, view: DevView) -> bool {
        view == self.dev_primary || self.layout.dev_is_visible(view)
    }

    fn toggle_dev_view(&mut self, view: DevView) -> bool {
        if !self.dev_view_visible(view) {
            self.layout.set_dev_visible(view, true);
            self.dev_focus = view;
            return true;
        }

        let visible = self.layout.visible_dev_views(self.dev_primary);
        if visible.len() == 1 {
            return false;
        }

        if view == self.dev_primary {
            let replacement = if self.dev_focus != view && self.dev_view_visible(self.dev_focus) {
                self.dev_focus
            } else {
                DevView::ALL
                    .into_iter()
                    .find(|candidate| *candidate != view && self.dev_view_visible(*candidate))
                    .expect("multiple visible Dev views require a replacement primary")
            };
            self.layout.set_dev_visible(view, false);
            self.layout.set_dev_visible(replacement, true);
            self.dev_primary = replacement;
            if self.dev_focus == view {
                self.dev_focus = replacement;
            }
        } else {
            self.layout.set_dev_visible(view, false);
            if self.dev_focus == view {
                self.dev_focus = self.dev_primary;
            }
        }
        true
    }

    fn make_focused_dev_view_primary(&mut self) {
        if self.active_workspace != Workspace::Dev || self.dev_focus == self.dev_primary {
            return;
        }
        let old_primary = self.dev_primary;
        self.layout.set_dev_visible(old_primary, true);
        self.layout.set_dev_visible(self.dev_focus, true);
        self.dev_primary = self.dev_focus;
    }

    fn make_focused_ops_pane_primary(&mut self) {
        let primary_index = match self.ops_layout_id() {
            layout::OpsLayoutId::MetricsExplore => match self.ops.metrics.focus {
                MetricsFocus::Chart => 0,
                MetricsFocus::Families => 1,
                MetricsFocus::Series => 2,
            },
            layout::OpsLayoutId::Configuration => match self.ops.configuration.focus() {
                configuration::ConfigurationFocus::Items => 0,
                configuration::ConfigurationFocus::Kinds => 1,
                configuration::ConfigurationFocus::Details => 2,
            },
            layout::OpsLayoutId::DeploymentRevision => match self.ops.deployments.explorer_focus {
                DeploymentExplorerFocus::Entries => 0,
                DeploymentExplorerFocus::Kinds => 1,
                DeploymentExplorerFocus::Details => 2,
            },
            _ => return,
        };
        let layout_id = self.ops_layout_id();
        self.layout.ops_panes_mut(layout_id).primary_index = primary_index;
    }

    fn move_layout_divider(&mut self, direction: KeyCode, cells: u16) {
        let Some(workspace_area) = self.geometry.workspace_body() else {
            return;
        };
        match self.active_workspace {
            Workspace::Ops if self.agent_details_open() || self.oplog_details_open() => {
                let area = self.ops_details_layout_area().unwrap_or(workspace_area);
                let layout_id = self.ops_layout_id();
                let pane_layout = self.layout.ops_panes(layout_id);
                let placement = pane_layout.placement;
                let delta = physical_ratio_delta(area, placement, direction, cells);
                if delta != 0 {
                    let requested = apply_ratio_delta(pane_layout.primary_ratio, delta);
                    self.layout.ops_panes_mut(layout_id).primary_ratio =
                        layout::clamp_ops_details_ratio(area, placement, requested);
                }
            }
            Workspace::Dev => {
                let area = workspace_area;
                let placement = self.layout.dev_placement;
                let visible = self.layout.visible_dev_views(self.dev_primary);
                if visible.len() < 2 {
                    return;
                }
                let primary_delta = physical_ratio_delta(area, placement, direction, cells);
                if primary_delta != 0 {
                    let requested = apply_ratio_delta(self.layout.dev_primary_ratio, primary_delta);
                    self.layout.dev_primary_ratio =
                        layout::clamp_dev_primary_ratio(area, placement, requested);
                    return;
                }
                if visible.len() == 3 {
                    let cross = placement.flipped();
                    let secondary_delta = physical_ratio_delta(area, cross, direction, cells);
                    if secondary_delta != 0 {
                        let requested =
                            apply_ratio_delta(self.layout.dev_secondary_ratio, secondary_delta);
                        self.layout.dev_secondary_ratio =
                            layout::clamp_dev_secondary_ratio(area, placement, requested);
                    }
                }
            }
            Workspace::Ops
                if matches!(
                    self.ops_layout_id(),
                    layout::OpsLayoutId::MetricsExplore
                        | layout::OpsLayoutId::DeploymentRevision
                        | layout::OpsLayoutId::Configuration
                ) =>
            {
                let layout_id = self.ops_layout_id();
                let pane_layout = self.layout.ops_panes(layout_id);
                let primary_delta =
                    physical_ratio_delta(workspace_area, pane_layout.placement, direction, cells);
                if primary_delta != 0 {
                    self.layout.ops_panes_mut(layout_id).primary_ratio =
                        apply_ratio_delta(pane_layout.primary_ratio, primary_delta);
                    return;
                }
                let secondary_delta = physical_ratio_delta(
                    workspace_area,
                    pane_layout.placement.flipped(),
                    direction,
                    cells,
                );
                if secondary_delta != 0 {
                    self.layout.ops_panes_mut(layout_id).secondary_ratio =
                        apply_ratio_delta(pane_layout.secondary_ratio, secondary_delta);
                }
            }
            Workspace::Ops => {}
        }
    }

    fn open_dev_workspace(&mut self, panel: DevView) {
        self.active_workspace = Workspace::Dev;
        self.layout.set_dev_visible(panel, true);
        self.dev_focus = panel;
    }

    fn toggle_dev_session_status(&mut self, view: DevView) {
        let hide_focused_view = self.dev_panel_focused(view);
        self.restore_default_mode();
        if !hide_focused_view || !self.toggle_dev_view(view) {
            self.open_dev_workspace(view);
        }
    }

    fn open_ops_workspace(&mut self, event_tx: Option<&TuiEventSender>) {
        self.active_workspace = Workspace::Ops;
        self.refresh_active_ops_destination(event_tx);
    }

    fn select_ops_destination(
        &mut self,
        destination: OpsDestination,
        event_tx: Option<&TuiEventSender>,
    ) {
        self.active_workspace = Workspace::Ops;
        self.ops.select_destination(destination);
        if destination == OpsDestination::Stream {
            self.ops.stream.mark_visible();
        }
        self.refresh_active_ops_destination(event_tx);
    }

    fn refresh_active_ops_destination(&mut self, event_tx: Option<&TuiEventSender>) {
        match self.ops.active_destination() {
            OpsDestination::Overview => {
                self.refresh_overview(event_tx, false);
            }
            OpsDestination::Deployments => {
                if self.ops.environment.snapshot.is_none() && !self.ops.environment.loading {
                    self.refresh_ops_environment(event_tx);
                }
                if self.ops.deployments.history.is_empty() && !self.ops.deployments.loading {
                    self.refresh_deployment_history(event_tx);
                }
            }
            OpsDestination::Agents => {
                if self.ops.agents.agents.is_empty() && !self.ops.agents.refresh_running {
                    self.refresh_agents(event_tx);
                }
            }
            OpsDestination::Oplog => self.refresh_oplog(event_tx),
            OpsDestination::Metrics => self.refresh_metrics(event_tx),
            OpsDestination::Configuration => self.refresh_configuration(event_tx, false),
            OpsDestination::Stream => self.ops.stream.mark_visible(),
        }
    }

    fn stream_target_candidate(&self) -> Option<AgentIdentity> {
        if self.ops.active_destination() == OpsDestination::Stream {
            return self
                .ops
                .current_stream()
                .cloned()
                .or_else(|| self.ops.stream.target.clone());
        }
        if self.ops.active_destination() == OpsDestination::Agents {
            if let Some(agent) = self.ops.current_agent() {
                return Some(agent.clone());
            }
            return match self.ops.agents.included.len() {
                0 => self
                    .filtered_agents()
                    .get(self.ops.agents.selected)
                    .map(|agent| agent.identity()),
                1 => self.ops.agents.included.iter().next().cloned(),
                _ => None,
            };
        }
        if self.ops.active_destination() == OpsDestination::Oplog {
            return self
                .ops
                .current_oplog()
                .and_then(|route| (route.agents.len() == 1).then(|| route.agents[0].clone()));
        }
        self.ops.stream.target.clone()
    }

    fn agent_handoff_scope(&self) -> Vec<AgentIdentity> {
        if let Some(agent) = self.ops.current_agent() {
            return vec![agent.clone()];
        }
        let mut agents = if self.ops.agents.included.is_empty() {
            self.filtered_agents()
                .get(self.ops.agents.selected)
                .map(|agent| vec![agent.identity()])
                .unwrap_or_default()
        } else {
            self.ops.agents.included.iter().cloned().collect::<Vec<_>>()
        };
        agents.sort_by(|left, right| {
            left.component
                .cmp(&right.component)
                .then_with(|| left.agent_id.cmp(&right.agent_id))
        });
        agents
    }

    fn oplog_selected_agent(&self) -> Option<AgentIdentity> {
        match self.ops.oplog.representation {
            OplogRepresentation::Entries => self
                .oplog_filtered_entries()
                .get(self.ops.oplog.selected)
                .map(|entry| AgentIdentity {
                    component: entry.component.clone(),
                    agent_id: entry.agent_id.clone(),
                }),
            OplogRepresentation::Grouped => {
                self.oplog_groups()
                    .get(self.ops.oplog.selected)
                    .map(|group| AgentIdentity {
                        component: group.component.clone(),
                        agent_id: group.agent_id.clone(),
                    })
            }
        }
    }

    fn related_exact_agent(&self) -> Option<AgentIdentity> {
        match self.ops.active_destination() {
            OpsDestination::Agents => self.stream_target_candidate(),
            OpsDestination::Oplog => self.oplog_selected_agent().or_else(|| {
                self.ops
                    .current_oplog()
                    .and_then(|route| (route.agents.len() == 1).then(|| route.agents[0].clone()))
            }),
            OpsDestination::Stream => self
                .ops
                .current_stream()
                .cloned()
                .or_else(|| self.ops.stream.target.clone()),
            OpsDestination::Metrics => self.metric_selected_agent(),
            _ => None,
        }
    }

    fn metric_selected_agent(&self) -> Option<AgentIdentity> {
        if self.ops.metrics.source != crate::model::local_observability::LocalMetricSource::Agents
            || self.ops.metrics.mode != MetricsMode::Explore
            || matches!(self.ops.current_route(), OpsRoute::MetricsPanel(_))
        {
            return None;
        }
        if self.ops.metrics.agent_scope.len() == 1 {
            return self.ops.metrics.agent_scope.first().cloned();
        }
        let agent_id = self
            .ops
            .metrics
            .series
            .get(self.ops.metrics.selected_series)?
            .agent_id
            .as_deref()?;
        let mut matches = self
            .ops
            .agents
            .agents
            .iter()
            .filter(|agent| agent.agent_id == agent_id)
            .map(AgentListItem::identity);
        let agent = matches.next()?;
        matches.next().is_none().then_some(agent)
    }

    fn stream_handoff_available(&self, agent: &AgentIdentity) -> bool {
        !self.stream_session_active() || self.ops.stream.target.as_ref() == Some(agent)
    }

    fn related_stream_available(&self) -> bool {
        self.related_exact_agent()
            .is_some_and(|agent| self.stream_handoff_available(&agent))
    }

    fn ops_handoff_scope(&self) -> Vec<AgentIdentity> {
        match self.ops.active_destination() {
            OpsDestination::Agents => self.agent_handoff_scope(),
            OpsDestination::Oplog => self
                .ops
                .current_oplog()
                .map(|route| route.agents.clone())
                .unwrap_or_default(),
            OpsDestination::Stream => self.related_exact_agent().into_iter().collect(),
            OpsDestination::Metrics
                if self.ops.metrics.source
                    == crate::model::local_observability::LocalMetricSource::Agents =>
            {
                self.ops.metrics.agent_scope.clone()
            }
            _ => Vec::new(),
        }
    }

    fn open_scope_in_oplog(
        &mut self,
        agents: Vec<AgentIdentity>,
        event_tx: Option<&TuiEventSender>,
    ) {
        if agents.is_empty() || agents.len() > oplog::HARD_AGENT_LIMIT {
            return;
        }
        self.ops.open_oplog(OplogRoute {
            agents,
            focus: None,
            from_unix_nanos: None,
            to_unix_nanos: None,
        });
        self.invalidate_oplog();
        self.refresh_oplog(event_tx);
    }

    fn open_scope_in_metrics(
        &mut self,
        agents: Vec<AgentIdentity>,
        event_tx: Option<&TuiEventSender>,
    ) {
        if agents.is_empty() || agents.len() > oplog::HARD_AGENT_LIMIT {
            return;
        }
        self.ops.metrics.source = crate::model::local_observability::LocalMetricSource::Agents;
        self.ops.metrics.agent_scope = agents;
        self.active_workspace = Workspace::Ops;
        self.ops.select_destination(OpsDestination::Metrics);
        self.reload_metrics(event_tx);
    }

    fn open_related_destination(
        &mut self,
        destination: OpsDestination,
        event_tx: Option<&TuiEventSender>,
    ) {
        match destination {
            OpsDestination::Agents => {
                let Some(agent) = self.related_exact_agent() else {
                    return;
                };
                self.active_workspace = Workspace::Ops;
                self.ops.open_agent(agent);
            }
            OpsDestination::Oplog if self.ops.active_destination() == OpsDestination::Metrics => {
                self.open_metric_sample_in_oplog(event_tx)
            }
            OpsDestination::Oplog => self.open_scope_in_oplog(self.ops_handoff_scope(), event_tx),
            OpsDestination::Metrics => {
                self.open_scope_in_metrics(self.ops_handoff_scope(), event_tx)
            }
            OpsDestination::Stream => {
                let Some(agent) = self.related_exact_agent() else {
                    return;
                };
                if !self.stream_handoff_available(&agent) {
                    return;
                }
                if self.ops.stream.target.as_ref() != Some(&agent) {
                    self.ops.stream.reset();
                }
                self.active_workspace = Workspace::Ops;
                self.ops.open_stream(agent);
                self.ops.stream.mark_visible();
            }
            OpsDestination::Overview
            | OpsDestination::Deployments
            | OpsDestination::Configuration => {}
        }
    }

    fn navigate_ops_breadcrumb(
        &mut self,
        destination: OpsDestination,
        depth: usize,
        event_tx: Option<&TuiEventSender>,
    ) {
        self.active_workspace = Workspace::Ops;
        self.restore_default_mode();
        if self.ops.truncate_route(destination, depth) {
            self.finish_ops_route_unwind(event_tx);
        }
    }

    fn finish_ops_route_unwind(&mut self, event_tx: Option<&TuiEventSender>) {
        match self.ops.active_destination() {
            OpsDestination::Oplog => {
                self.invalidate_oplog();
                self.refresh_oplog(event_tx);
            }
            OpsDestination::Deployments => {
                let visible = self.deployment_history_visible_len();
                self.ops.deployments.selected =
                    self.ops.deployments.selected.min(visible.saturating_sub(1));
                self.ops.deployments.table_first_visible.set(0);
                self.ops.deployments.scroll = 0;
            }
            _ => {}
        }
    }

    fn activate_ops_control(
        &mut self,
        group: usize,
        choice: usize,
        event_tx: Option<&TuiEventSender>,
    ) {
        match self.ops.active_destination() {
            OpsDestination::Oplog => match (group, choice) {
                (0, 0) => self.set_oplog_representation(OplogRepresentation::Grouped, event_tx),
                (0, 1) => self.set_oplog_representation(OplogRepresentation::Entries, event_tx),
                (1, 0) => self.set_oplog_order(OplogOrder::Newest),
                (1, 1) => self.set_oplog_order(OplogOrder::Oldest),
                (2, 0) => {
                    self.ops.oplog.input_kind = OplogInputKind::Loaded;
                    self.mode.replace(InteractionMode::OplogFilter);
                }
                (2, 1) => {
                    self.ops.oplog.input_kind = OplogInputKind::Server;
                    self.mode.replace(InteractionMode::OplogFilter);
                }
                _ => {}
            },
            OpsDestination::Metrics => match (group, choice) {
                (0, 0) => self.set_metrics_mode(MetricsMode::Dashboard, event_tx),
                (0, 1) => self.set_metrics_mode(MetricsMode::Explore, event_tx),
                (1, 0) => self.set_metrics_source(
                    crate::model::local_observability::LocalMetricSource::Agents,
                    event_tx,
                ),
                (1, 1) => self.set_metrics_source(
                    crate::model::local_observability::LocalMetricSource::Services,
                    event_tx,
                ),
                (2, 0) => self.set_metrics_live(true, event_tx),
                (2, 1) => self.set_metrics_live(false, event_tx),
                _ => {}
            },
            OpsDestination::Deployments
                if matches!(self.ops.current_route(), OpsRoute::DeploymentCompare(_)) =>
            {
                if let Some(route) = self.ops.deployment_compare_mut() {
                    route.focus = match (group, choice) {
                        (0, 0) => DeploymentCompareFocus::Base,
                        (0, 1) => DeploymentCompareFocus::Target,
                        _ => route.focus,
                    };
                }
            }
            OpsDestination::Configuration if group == 0 => {
                if let Some(scope) = ConfigurationScope::ALL.get(choice).copied()
                    && scope != self.ops.configuration.scope
                {
                    self.ops.configuration.select_scope(scope);
                    self.refresh_configuration(event_tx, false);
                }
            }
            OpsDestination::Overview
            | OpsDestination::Agents
            | OpsDestination::Stream
            | OpsDestination::Deployments
            | OpsDestination::Configuration => {}
        }
    }

    fn open_agent_scope_in_oplog(&mut self, event_tx: Option<&TuiEventSender>) {
        self.open_scope_in_oplog(self.agent_handoff_scope(), event_tx);
    }

    fn open_agent_scope_in_metrics(&mut self, event_tx: Option<&TuiEventSender>) {
        self.open_scope_in_metrics(self.agent_handoff_scope(), event_tx);
    }

    fn use_environment_metrics_scope(&mut self, event_tx: Option<&TuiEventSender>) {
        self.ops.metrics.agent_scope.clear();
        self.reload_metrics(event_tx);
    }

    fn stream_session_active(&self) -> bool {
        !matches!(
            self.ops.stream.status,
            StreamStatus::Disconnected | StreamStatus::Failed(_)
        )
    }

    fn toggle_stream_session(&mut self, event_tx: Option<&TuiEventSender>) {
        if self.ops.active_destination() == OpsDestination::Stream && self.stream_session_active() {
            self.ops.stream.disconnect();
            return;
        }
        let Some(target) = self.stream_target_candidate() else {
            self.ops.stream.status = StreamStatus::Failed(
                "Select one exact Agent before connecting the Stream".to_string(),
            );
            return;
        };
        self.ops.open_stream(target.clone());
        self.active_workspace = Workspace::Ops;
        self.start_stream(target, event_tx);
    }

    fn start_stream(&mut self, target: AgentIdentity, event_tx: Option<&TuiEventSender>) {
        let Some(event_tx) = event_tx.cloned() else {
            return;
        };
        let Some(context_executor) = self.context_executor.clone() else {
            self.ops.stream.status =
                StreamStatus::Failed("TUI context executor is not available".to_string());
            return;
        };
        let context_id = context_executor.current_context_id();
        let generation = self.ops.stream.prepare_connect(target.clone(), context_id);
        let control_tx = event_tx.control();
        let output_tx = event_tx.output();
        let auth_presenter = Some(tui_auth_presenter(&event_tx));
        let task = context_executor.spawn(
            event_tx.control(),
            auth_presenter,
            move |launch_context| async move {
                stream::run_session(
                    launch_context.into_context(),
                    target,
                    generation,
                    control_tx,
                    output_tx,
                )
                .await
            },
            move |result| TuiEvent::Ops(OpsEvent::StreamSessionFinished { generation, result }),
        );
        self.ops.stream.attach_task(task);
    }

    fn open_agent_ssh(&mut self, event_tx: Option<&TuiEventSender>) {
        let Some(target) = self.stream_target_candidate() else {
            return;
        };
        self.active_workspace = Workspace::Ops;
        let already_open =
            matches!(self.ops.current_route(), OpsRoute::Ssh(current) if *current == target);
        let retained = self.ops.ssh.target.as_ref() == Some(&target)
            && self.ops.ssh.status != SshStatus::Disconnected;
        if !already_open {
            self.ops.open_ssh(target.clone());
        }
        if retained {
            if already_open && self.ops.ssh.status == SshStatus::Failed {
                self.start_ssh_connect(target, event_tx);
            } else if self.ops.ssh.status == SshStatus::Ready {
                self.mode.replace(InteractionMode::SshInput);
            }
            return;
        }
        self.start_ssh_connect(target, event_tx);
    }

    fn start_ssh_connect(&mut self, target: AgentIdentity, event_tx: Option<&TuiEventSender>) {
        let generation = self.ops.ssh.begin_connect(target.clone());
        let Some(event_tx) = event_tx.cloned() else {
            self.ops
                .ssh
                .failed("TUI event channel is not available".to_string());
            return;
        };
        let Some(context_executor) = self.context_executor.clone() else {
            self.ops
                .ssh
                .failed("TUI context executor is not available".to_string());
            return;
        };
        let auth_presenter = Some(tui_auth_presenter(&event_tx));
        context_executor.spawn(
            event_tx.control(),
            auth_presenter,
            move |launch_context| async move {
                let handler = SshCommandHandler::new(launch_context.into_context());
                let tool = ToolName::try_from("bash").map_err(anyhow::Error::msg)?;
                let session = handler
                    .connect_embedded(RawAgentId(target.agent_id), tool, None, None)
                    .await?;
                let editor = handler.editor_services(&session).await;
                Ok((session, editor))
            },
            move |result| TuiEvent::Ops(OpsEvent::SshConnected { generation, result }),
        );
    }

    fn finish_ssh_connect(
        &mut self,
        generation: u64,
        result: TuiContextTaskResult<(crate::command_handler::SshSession, SshEditorServices)>,
    ) {
        if generation != self.ops.ssh.generation {
            return;
        }
        let (context_id, result, logs) = result.into_parts();
        match result {
            Ok((session, editor)) => {
                self.ops.ssh.connected(context_id, session, editor);
                if matches!(self.ops.current_route(), OpsRoute::Ssh(_)) {
                    self.mode.replace(InteractionMode::SshInput);
                }
            }
            Err(error) => self.ops.ssh.failed(agent_refresh_error(error, logs)),
        }
    }

    fn submit_ssh_command(&mut self, event_tx: Option<&TuiEventSender>) {
        if self.ops.ssh.status != SshStatus::Ready {
            return;
        }
        if self.ops.ssh.input.trim().is_empty() {
            return;
        }
        let script = std::mem::take(&mut self.ops.ssh.input);
        self.ops.ssh.cursor = 0;
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let Some(mut session) = self.ops.ssh.begin_command(script.clone(), cancel_tx) else {
            return;
        };
        let generation = self.ops.ssh.generation;
        let Some(event_tx) = event_tx.cloned() else {
            self.ops
                .ssh
                .failed("TUI event channel is not available".to_string());
            return;
        };
        let Some(context_executor) = self.context_executor.clone() else {
            self.ops
                .ssh
                .failed("TUI context executor is not available".to_string());
            return;
        };
        let auth_presenter = Some(tui_auth_presenter(&event_tx));
        context_executor.spawn(
            event_tx.control(),
            auth_presenter,
            move |launch_context| async move {
                let handler = SshCommandHandler::new(launch_context.into_context());
                let result = handler.run_embedded(&mut session, script, cancel_rx).await;
                Ok((session, result))
            },
            move |result| TuiEvent::Ops(OpsEvent::SshCommandFinished { generation, result }),
        );
    }

    fn finish_ssh_command(
        &mut self,
        generation: u64,
        result: TuiContextTaskResult<(
            crate::command_handler::SshSession,
            crate::command_handler::EmbeddedSshResult,
        )>,
    ) {
        if generation != self.ops.ssh.generation {
            return;
        }
        let (context_id, result, logs) = result.into_parts();
        match result {
            Ok((session, result)) => self.ops.ssh.finish_command(context_id, session, result),
            Err(error) => self.ops.ssh.failed(agent_refresh_error(error, logs)),
        }
    }

    fn request_ssh_completion(&mut self, event_tx: Option<&TuiEventSender>) {
        let Some((generation, line, cursor, editor)) = self.ops.ssh.begin_completion() else {
            return;
        };
        let Some(event_tx) = event_tx else {
            self.ops.ssh.clear_completion();
            return;
        };
        let sender = event_tx.control();
        tokio::task::spawn_blocking(move || {
            let candidates = editor.complete(&line, cursor);
            let _ = sender.blocking_send(TuiEvent::Ops(OpsEvent::SshCompletionFinished {
                generation,
                line,
                cursor,
                candidates,
            }));
        });
    }

    fn handle_ssh_input_key(&mut self, key: KeyEvent, event_tx: Option<&TuiEventSender>) {
        if key.code == KeyCode::Char('c')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && self.ops.ssh.status == SshStatus::Running
        {
            self.ops.ssh.cancel_command();
            return;
        }
        if key.code == KeyCode::Char('x') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_leader();
            return;
        }
        if key.code == KeyCode::Char('p') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_palette(self.palette.scope);
            return;
        }
        if key.code == KeyCode::Char('h') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_help();
            return;
        }
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.request_quit();
            return;
        }
        match key.code {
            KeyCode::Esc => self.mode.replace(InteractionMode::Normal),
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.submit_ssh_command(event_tx)
            }
            KeyCode::Enter if self.ops.ssh.apply_completion() => {}
            KeyCode::Enter if self.ops.ssh.input_is_complete() => self.submit_ssh_command(event_tx),
            KeyCode::Enter => {
                self.ops.ssh.clear_completion();
                self.ops.ssh.input.insert(self.ops.ssh.cursor, '\n');
                self.ops.ssh.cursor += 1;
                self.ops.ssh.history_cursor = None;
            }
            KeyCode::Tab if self.ops.ssh.completion.pending => {}
            KeyCode::Tab if self.ops.ssh.completion.candidates.is_empty() => {
                self.request_ssh_completion(event_tx)
            }
            KeyCode::Tab => {
                self.ops.ssh.apply_completion();
            }
            KeyCode::BackTab if !self.ops.ssh.completion.candidates.is_empty() => {
                self.ops.ssh.select_completion(false)
            }
            KeyCode::Left if key.modifiers.contains(KeyModifiers::ALT) => {
                self.ops.ssh.clear_completion();
                self.ops.ssh.cursor =
                    previous_word_boundary(&self.ops.ssh.input, self.ops.ssh.cursor)
            }
            KeyCode::Right if key.modifiers.contains(KeyModifiers::ALT) => {
                self.ops.ssh.clear_completion();
                self.ops.ssh.cursor = next_word_boundary(&self.ops.ssh.input, self.ops.ssh.cursor)
            }
            KeyCode::Left => {
                self.ops.ssh.clear_completion();
                self.ops.ssh.cursor =
                    previous_char_boundary(&self.ops.ssh.input, self.ops.ssh.cursor)
            }
            KeyCode::Right => {
                self.ops.ssh.clear_completion();
                self.ops.ssh.cursor = next_char_boundary(&self.ops.ssh.input, self.ops.ssh.cursor)
            }
            KeyCode::Home | KeyCode::Char('a')
                if key.code == KeyCode::Home || key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.ops.ssh.clear_completion();
                self.ops.ssh.cursor = current_line_start(&self.ops.ssh.input, self.ops.ssh.cursor);
            }
            KeyCode::End | KeyCode::Char('e')
                if key.code == KeyCode::End || key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.ops.ssh.clear_completion();
                self.ops.ssh.cursor = current_line_end(&self.ops.ssh.input, self.ops.ssh.cursor);
            }
            KeyCode::Backspace => {
                self.ops.ssh.clear_completion();
                let previous = previous_char_boundary(&self.ops.ssh.input, self.ops.ssh.cursor);
                self.ops.ssh.input.drain(previous..self.ops.ssh.cursor);
                self.ops.ssh.cursor = previous;
            }
            KeyCode::Delete => {
                self.ops.ssh.clear_completion();
                let next = next_char_boundary(&self.ops.ssh.input, self.ops.ssh.cursor);
                self.ops.ssh.input.drain(self.ops.ssh.cursor..next);
            }
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.ops.ssh.clear_completion();
                let previous = previous_word_boundary(&self.ops.ssh.input, self.ops.ssh.cursor);
                self.ops.ssh.input.drain(previous..self.ops.ssh.cursor);
                self.ops.ssh.cursor = previous;
                self.ops.ssh.history_cursor = None;
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.ops.ssh.clear_completion();
                let start = current_line_start(&self.ops.ssh.input, self.ops.ssh.cursor);
                self.ops.ssh.input.drain(start..self.ops.ssh.cursor);
                self.ops.ssh.cursor = start;
                self.ops.ssh.history_cursor = None;
            }
            KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.ops.ssh.clear_completion();
                let end = current_line_end(&self.ops.ssh.input, self.ops.ssh.cursor);
                self.ops.ssh.input.drain(self.ops.ssh.cursor..end);
                self.ops.ssh.history_cursor = None;
            }
            KeyCode::Up if !self.ops.ssh.completion.candidates.is_empty() => {
                self.ops.ssh.select_completion(false)
            }
            KeyCode::Down if !self.ops.ssh.completion.candidates.is_empty() => {
                self.ops.ssh.select_completion(true)
            }
            KeyCode::Up => {
                self.ops.ssh.clear_completion();
                let next = self.ops.ssh.history_cursor.map_or_else(
                    || self.ops.ssh.history.len().checked_sub(1),
                    |cursor| cursor.checked_sub(1),
                );
                if let Some(cursor) = next {
                    self.ops.ssh.history_cursor = Some(cursor);
                    self.ops.ssh.input = self.ops.ssh.history[cursor].clone();
                    self.ops.ssh.cursor = self.ops.ssh.input.len();
                }
            }
            KeyCode::Down => {
                self.ops.ssh.clear_completion();
                if let Some(cursor) = self.ops.ssh.history_cursor {
                    if cursor + 1 < self.ops.ssh.history.len() {
                        self.ops.ssh.history_cursor = Some(cursor + 1);
                        self.ops.ssh.input = self.ops.ssh.history[cursor + 1].clone();
                    } else {
                        self.ops.ssh.history_cursor = None;
                        self.ops.ssh.input.clear();
                    }
                    self.ops.ssh.cursor = self.ops.ssh.input.len();
                }
            }
            KeyCode::PageUp => self.ops.ssh.scroll_up(10),
            KeyCode::PageDown => self.ops.ssh.scroll_down(10),
            KeyCode::Char(character)
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                self.ops.ssh.clear_completion();
                self.ops.ssh.input.insert(self.ops.ssh.cursor, character);
                self.ops.ssh.cursor += character.len_utf8();
                self.ops.ssh.history_cursor = None;
            }
            _ => {}
        }
    }

    fn oplog_scope(&self) -> Option<Vec<OplogAgent>> {
        self.ops.current_oplog().map(|route| {
            route
                .agents
                .iter()
                .map(|agent| OplogAgent {
                    component: agent.component.clone(),
                    agent_id: agent.agent_id.clone(),
                })
                .collect()
        })
    }

    fn refresh_oplog(&mut self, event_tx: Option<&TuiEventSender>) {
        if self.ops.oplog.loading {
            return;
        }
        let Some(agents) = self.oplog_scope() else {
            self.ops.oplog.error = Some(
                "Oplog has no Agent scope; use an Agent action to open the selected Agent or included set"
                    .to_string(),
            );
            return;
        };
        if agents.is_empty() {
            self.ops.oplog.error = Some("Select an Agent before opening Oplog".to_string());
            return;
        }
        if agents.len() > oplog::HARD_AGENT_LIMIT {
            self.ops.oplog.error = Some(format!(
                "Oplog is limited to {} Agents; narrow the loaded filter or include fewer Agents",
                oplog::HARD_AGENT_LIMIT
            ));
            return;
        }
        let route = self.ops.current_oplog().cloned();
        self.ops.oplog.applied_query.from = route
            .as_ref()
            .and_then(|route| route.from_unix_nanos)
            .and_then(datetime_from_unix_nanos);
        self.ops.oplog.applied_query.to = route
            .as_ref()
            .and_then(|route| route.to_unix_nanos)
            .and_then(datetime_from_unix_nanos);
        let focus = route.and_then(|route| route.focus);
        let requests = agents
            .into_iter()
            .map(|agent| {
                let position = focus
                    .as_ref()
                    .filter(|focus| {
                        focus.agent.component == agent.component
                            && focus.agent.agent_id == agent.agent_id
                    })
                    .map(|focus| OplogLoadPosition::Around(focus.index))
                    .unwrap_or_else(|| {
                        if self.ops.oplog.applied_query.active() {
                            OplogLoadPosition::Search(None)
                        } else {
                            OplogLoadPosition::Latest
                        }
                    });
                OplogAgentRequest { agent, position }
            })
            .collect();
        self.ops.oplog.pending_focus = focus.map(|focus| {
            (
                OplogAgent {
                    component: focus.agent.component,
                    agent_id: focus.agent.agent_id,
                },
                focus.index,
            )
        });
        self.start_oplog_load(requests, false, event_tx);
    }

    fn start_oplog_load(
        &mut self,
        requests: Vec<OplogAgentRequest>,
        append: bool,
        event_tx: Option<&TuiEventSender>,
    ) {
        if requests.is_empty() {
            self.ops.oplog.paused = false;
            return;
        }
        let Some(event_tx) = event_tx.cloned() else {
            return;
        };
        let Some(context_executor) = self.context_executor.clone() else {
            self.ops.oplog.error = Some("TUI context executor is not available".to_string());
            return;
        };
        self.ops.oplog.generation = self.ops.oplog.generation.saturating_add(1);
        let generation = self.ops.oplog.generation;
        self.ops.oplog.loading = true;
        self.ops.oplog.paused = false;
        self.ops.oplog.stopped = false;
        self.ops.oplog.error = None;
        self.ops.oplog.context_id = Some(context_executor.current_context_id());
        let query = self.ops.oplog.applied_query.clone();
        let auth_presenter = Some(tui_auth_presenter(&event_tx));
        let task = context_executor.spawn(
            event_tx.control(),
            auth_presenter,
            move |launch_context| async move {
                oplog::load(launch_context.into_context(), requests, query, append).await
            },
            move |result| TuiEvent::Ops(OpsEvent::OplogRefreshFinished { generation, result }),
        );
        self.ops.oplog.task = Some(task);
    }

    fn finish_oplog_refresh(
        &mut self,
        generation: u64,
        result: TuiContextTaskResult<OplogRefreshPayload>,
    ) {
        if generation != self.ops.oplog.generation {
            return;
        }
        let (context_id, result, logs) = result.into_parts();
        if Some(context_id) != self.ops.oplog.context_id {
            return;
        }
        self.ops.oplog.task = None;
        self.ops.oplog.loading = false;
        self.ops.oplog.stopped = false;
        match result {
            Ok(payload) => {
                let selected = self.oplog_selection_key();
                if payload.append {
                    for agent in payload.agents {
                        if !self.ops.oplog.agents.contains(&agent) {
                            self.ops.oplog.agents.push(agent);
                        }
                    }
                    self.ops.oplog.entries.extend(payload.entries);
                    let mut seen = HashSet::new();
                    self.ops.oplog.entries.retain(|entry| {
                        seen.insert((
                            entry.component.clone(),
                            entry.agent_id.clone(),
                            entry.presentation.index,
                        ))
                    });
                    for progress in payload.progress {
                        if let Some(existing) = self
                            .ops
                            .oplog
                            .progress
                            .iter_mut()
                            .find(|existing| existing.agent == progress.agent)
                        {
                            *existing = progress;
                        } else {
                            self.ops.oplog.progress.push(progress);
                        }
                    }
                    self.ops.oplog.failures.extend(payload.failures);
                } else {
                    self.ops.oplog.agents = payload.agents;
                    self.ops.oplog.entries = payload.entries;
                    self.ops.oplog.progress = payload.progress;
                    self.ops.oplog.failures = payload.failures;
                }
                self.sort_oplog_entries();
                self.ops.oplog.paused = self
                    .ops
                    .oplog
                    .progress
                    .iter()
                    .any(|progress| progress.has_more);
                self.ops.oplog.selected = self
                    .ops
                    .oplog
                    .selected
                    .min(self.oplog_visible_len().saturating_sub(1));
                if let Some((agent, index)) = self.ops.oplog.pending_focus.take()
                    && let Some(position) = self.ops.oplog.entries.iter().position(|entry| {
                        entry.component == agent.component
                            && entry.agent_id == agent.agent_id
                            && entry.presentation.index == index
                    })
                {
                    self.ops.oplog.representation = OplogRepresentation::Entries;
                    self.ops.oplog.selected = position;
                } else {
                    self.restore_oplog_selection(selected);
                }
                self.ops.oplog.details_scroll = 0;
                self.ops.oplog.reveal_selection(self.oplog_visible_len());
                self.ops.oplog.error = None;
            }
            Err(error) => self.ops.oplog.error = Some(agent_refresh_error(error, logs)),
        }
    }

    fn apply_oplog_query(&mut self, event_tx: Option<&TuiEventSender>) {
        let query = self.ops.oplog.query.trim().to_string();
        if query == self.ops.oplog.applied_query.text && !self.ops.oplog.entries.is_empty() {
            return;
        }
        self.ops.oplog.query = query.clone();
        self.ops.oplog.applied_query.text = query;
        self.ops.oplog.selected = 0;
        self.ops.oplog.list_first_visible.set(0);
        self.ops.oplog.details_scroll = 0;
        self.ops.clear_oplog_focus();
        self.refresh_oplog(event_tx);
    }

    fn oplog_filter_changed(&mut self) {
        self.ops.oplog.selected = 0;
        self.ops.oplog.list_first_visible.set(0);
        self.ops.oplog.details_scroll = 0;
    }

    fn load_selected_oplog_context(&mut self, event_tx: Option<&TuiEventSender>) {
        let target = match self.ops.oplog.representation {
            OplogRepresentation::Entries => self
                .oplog_filtered_entries()
                .get(self.ops.oplog.selected)
                .map(|entry| {
                    (
                        OplogAgent {
                            component: entry.component.clone(),
                            agent_id: entry.agent_id.clone(),
                        },
                        entry.presentation.index,
                    )
                }),
            OplogRepresentation::Grouped => {
                self.oplog_groups()
                    .get(self.ops.oplog.selected)
                    .map(|group| {
                        (
                            OplogAgent {
                                component: group.component.clone(),
                                agent_id: group.agent_id.clone(),
                            },
                            group.first_index,
                        )
                    })
            }
        };
        let Some((agent, index)) = target else {
            return;
        };
        self.ops.oplog.query.clear();
        self.ops.oplog.applied_query = oplog::OplogQuery::default();
        self.ops.oplog.loaded_filter.clear();
        self.ops.oplog.input_kind = OplogInputKind::Loaded;
        self.ops.oplog.pending_focus = Some((agent.clone(), index));
        self.start_oplog_load(
            vec![OplogAgentRequest {
                agent,
                position: OplogLoadPosition::Around(index),
            }],
            false,
            event_tx,
        );
    }

    fn load_more_oplog(&mut self, event_tx: Option<&TuiEventSender>) {
        if self.ops.oplog.loading {
            return;
        }
        if self.ops.oplog.stopped && self.ops.oplog.progress.is_empty() {
            self.refresh_oplog(event_tx);
            return;
        }
        let search = self.ops.oplog.applied_query.active();
        let requests = self
            .ops
            .oplog
            .progress
            .iter()
            .filter(|progress| progress.has_more)
            .filter_map(|progress| {
                let position = if search {
                    Some(OplogLoadPosition::Search(progress.next.clone()))
                } else {
                    progress.oldest_loaded_index.map(OplogLoadPosition::Before)
                }?;
                Some(OplogAgentRequest {
                    agent: progress.agent.clone(),
                    position,
                })
            })
            .collect::<Vec<_>>();
        self.start_oplog_load(requests, true, event_tx);
    }

    fn stop_oplog(&mut self) {
        if !self.ops.oplog.loading {
            return;
        }
        self.ops.oplog.generation = self.ops.oplog.generation.saturating_add(1);
        if let Some(task) = self.ops.oplog.task.take() {
            task.abort();
        }
        self.ops.oplog.loading = false;
        self.ops.oplog.paused = true;
        self.ops.oplog.stopped = true;
    }

    fn invalidate_oplog(&mut self) {
        if let Some(task) = self.ops.oplog.task.take() {
            task.abort();
        }
        let representation = self.ops.oplog.representation;
        let order = self.ops.oplog.order;
        let input_kind = self.ops.oplog.input_kind;
        let details_visible = self.ops.oplog.details_visible;
        let generation = self.ops.oplog.generation.saturating_add(1);
        let mut oplog = OplogState::default();
        oplog.generation = generation;
        oplog.representation = representation;
        oplog.order = order;
        oplog.input_kind = input_kind;
        oplog.details_visible = details_visible;
        self.ops.oplog = oplog;
    }

    fn move_oplog_selection(&mut self, down: bool) {
        self.move_oplog_selection_by(1, down);
    }

    fn move_oplog_selection_by(&mut self, amount: usize, down: bool) {
        let last = self.oplog_visible_len().saturating_sub(1);
        self.ops.oplog.selected = if down {
            self.ops.oplog.selected.saturating_add(amount).min(last)
        } else {
            self.ops.oplog.selected.saturating_sub(amount)
        };
        self.ops.oplog.details_scroll = 0;
        self.ops.oplog.reveal_selection(self.oplog_visible_len());
    }

    fn select_first_oplog_entry(&mut self) {
        self.ops.oplog.selected = 0;
        self.ops.oplog.details_scroll = 0;
        self.ops.oplog.list_first_visible.set(0);
    }

    fn select_last_oplog_entry(&mut self) {
        self.ops.oplog.selected = self.oplog_visible_len().saturating_sub(1);
        self.ops.oplog.details_scroll = 0;
        self.ops.oplog.reveal_selection(self.oplog_visible_len());
    }

    fn set_oplog_representation(
        &mut self,
        representation: OplogRepresentation,
        _event_tx: Option<&TuiEventSender>,
    ) {
        let selected = self.oplog_selection_key();
        self.ops.oplog.representation = representation;
        self.restore_oplog_selection(selected);
        self.ops.oplog.details_scroll = 0;
        self.ops.oplog.reveal_selection(self.oplog_visible_len());
        self.ops.oplog.error = None;
    }

    fn set_oplog_order(&mut self, order: OplogOrder) {
        if self.ops.oplog.order == order {
            return;
        }
        let selected = self.oplog_selection_key();
        self.ops.oplog.order = order;
        self.sort_oplog_entries();
        self.restore_oplog_selection(selected);
        self.ops.oplog.reveal_selection(self.oplog_visible_len());
    }

    fn oplog_visible_len(&self) -> usize {
        match self.ops.oplog.representation {
            OplogRepresentation::Grouped => self.oplog_groups().len(),
            OplogRepresentation::Entries => self.oplog_filtered_entries().len(),
        }
    }

    fn oplog_filtered_entries(&self) -> Vec<&oplog::OplogEntry> {
        oplog::filtered_entries(&self.ops.oplog.entries, &self.ops.oplog.loaded_filter)
    }

    fn oplog_groups(&self) -> Vec<oplog::OplogGroup> {
        oplog::grouped_entries(
            &self.ops.oplog.entries,
            &self.ops.oplog.loaded_filter,
            !self.ops.oplog.applied_query.active(),
        )
    }

    fn sort_oplog_entries(&mut self) {
        let order = self.ops.oplog.order;
        self.ops.oplog.entries.sort_by(|left, right| match order {
            OplogOrder::Newest => right
                .presentation
                .timestamp
                .cmp(&left.presentation.timestamp)
                .then_with(|| left.agent_id.cmp(&right.agent_id))
                .then_with(|| right.presentation.index.cmp(&left.presentation.index)),
            OplogOrder::Oldest => left
                .presentation
                .timestamp
                .cmp(&right.presentation.timestamp)
                .then_with(|| left.agent_id.cmp(&right.agent_id))
                .then_with(|| left.presentation.index.cmp(&right.presentation.index)),
        });
    }

    fn oplog_selection_key(
        &self,
    ) -> Option<(String, String, Option<OplogEntryGroupKey>, u64, bool)> {
        match self.ops.oplog.representation {
            OplogRepresentation::Entries => self
                .oplog_filtered_entries()
                .get(self.ops.oplog.selected)
                .map(|entry| {
                    (
                        entry.component.clone(),
                        entry.agent_id.clone(),
                        entry.presentation.group.clone(),
                        entry.presentation.index,
                        true,
                    )
                }),
            OplogRepresentation::Grouped => {
                self.oplog_groups()
                    .get(self.ops.oplog.selected)
                    .map(|group| {
                        (
                            group.component.clone(),
                            group.agent_id.clone(),
                            group.group.clone(),
                            group.first_index,
                            false,
                        )
                    })
            }
        }
    }

    fn restore_oplog_selection(
        &mut self,
        key: Option<(String, String, Option<OplogEntryGroupKey>, u64, bool)>,
    ) {
        let Some((component, agent_id, group, index, exact)) = key else {
            self.ops.oplog.selected = self
                .ops
                .oplog
                .selected
                .min(self.oplog_visible_len().saturating_sub(1));
            return;
        };
        let position = match self.ops.oplog.representation {
            OplogRepresentation::Entries => {
                self.oplog_filtered_entries().iter().position(|entry| {
                    entry.component == component
                        && entry.agent_id == agent_id
                        && if exact {
                            entry.presentation.index == index
                        } else if group.is_some() {
                            entry.presentation.group == group || entry.presentation.index == index
                        } else {
                            entry.presentation.index == index
                        }
                })
            }
            OplogRepresentation::Grouped => self.oplog_groups().iter().position(|entry| {
                entry.component == component
                    && entry.agent_id == agent_id
                    && if group.is_some() {
                        entry.group == group
                    } else {
                        entry.first_index == index
                    }
            }),
        };
        self.ops.oplog.selected = position.unwrap_or(0);
    }

    fn toggle_oplog_details(&mut self) {
        self.ops.oplog.details_visible = !self.ops.oplog.details_visible;
        if !self.ops.oplog.details_visible {
            self.ops.oplog.focus = OplogFocus::List;
        }
    }

    fn scroll_oplog_details_up(&mut self, amount: usize) {
        self.ops.oplog.details_scroll = self.ops.oplog.details_scroll.saturating_sub(amount);
    }

    fn scroll_oplog_details_down(&mut self, amount: usize) {
        self.ops.oplog.details_scroll = self.ops.oplog.details_scroll.saturating_add(amount);
        self.ops.oplog.clamp_details_scroll();
    }

    fn scroll_oplog_details_bottom(&mut self) {
        self.ops.oplog.details_scroll = self
            .ops
            .oplog
            .details_content_height
            .get()
            .saturating_sub(self.ops.oplog.details_viewport_height.get());
    }

    fn refresh_configuration(&mut self, event_tx: Option<&TuiEventSender>, force: bool) {
        let kind = self.ops.configuration.selected_kind();
        if self.ops.configuration.loading == Some(kind) {
            return;
        }
        if !force && self.ops.configuration.is_loaded(kind) {
            return;
        }
        let Some(event_tx) = event_tx.cloned() else {
            return;
        };
        let Some(context_executor) = self.context_executor.clone() else {
            return;
        };

        let (generation, scope, kind) = self
            .ops
            .configuration
            .begin_load(context_executor.current_context_id());
        let environment_reference = self.selected_target.environment_reference.clone();
        let server = configuration::ServerResourceSnapshot {
            status: self.server.run.status.title().to_string(),
            command: (self.server.run.id > 0).then(|| command_display(&self.server.run.args)),
            router_port: self
                .server
                .run
                .bound_ports
                .as_ref()
                .map(|ports| ports.router_port),
            custom_request_port: self
                .server
                .run
                .bound_ports
                .as_ref()
                .map(|ports| ports.custom_request_port),
            mcp_port: self
                .server
                .run
                .bound_ports
                .as_ref()
                .map(|ports| ports.mcp_port),
            exit_code: self.server.run.exit_code,
        };
        let auth_presenter = Some(tui_auth_presenter(&event_tx));
        context_executor.spawn(
            event_tx.control(),
            auth_presenter,
            move |launch_context| async move {
                configuration::load(
                    launch_context.into_context(),
                    environment_reference.as_ref(),
                    scope,
                    kind,
                    server,
                    force,
                )
                .await
            },
            move |result| {
                TuiEvent::Ops(OpsEvent::ConfigurationRefreshFinished { generation, result })
            },
        );
    }

    fn finish_configuration_refresh(
        &mut self,
        generation: u64,
        result: TuiContextTaskResult<ConfigurationRefreshPayload>,
    ) {
        if generation != self.ops.configuration.generation {
            return;
        }
        let (context_id, result, logs) = result.into_parts();
        if Some(context_id) != self.ops.configuration.context_id {
            return;
        }
        self.ops.configuration.finish(
            generation,
            context_id,
            result.map_err(|error| anyhow::anyhow!(agent_refresh_error(error, logs))),
        );
    }

    fn invalidate_configuration(&mut self) {
        self.ops.configuration.invalidate();
    }

    fn move_configuration_selection(&mut self, down: bool, event_tx: Option<&TuiEventSender>) {
        if self.ops.configuration.move_selection(down) {
            self.refresh_configuration(event_tx, false);
        }
    }

    fn refresh_overview(&mut self, event_tx: Option<&TuiEventSender>, force: bool) {
        if force || (self.ops.environment.snapshot.is_none() && !self.ops.environment.loading) {
            self.refresh_ops_environment(event_tx);
        }
        self.refresh_overview_observability(event_tx, force);
    }

    fn refresh_overview_observability(&mut self, event_tx: Option<&TuiEventSender>, force: bool) {
        if self.ops.overview.observability.loading
            || (!force && self.ops.overview.observability.value.is_some())
        {
            return;
        }
        let Some(event_tx) = event_tx.cloned() else {
            return;
        };
        let Some(context_executor) = self.context_executor.clone() else {
            self.ops.overview.observability.error =
                Some("TUI context executor is not available".to_string());
            return;
        };
        let generation = self
            .ops
            .overview
            .observability
            .begin(context_executor.current_context_id());
        let auth_presenter = Some(tui_auth_presenter(&event_tx));
        let task = context_executor.spawn(
            event_tx.control(),
            auth_presenter,
            move |launch_context| async move {
                overview::load_observability(launch_context.into_context()).await
            },
            move |result| {
                TuiEvent::Ops(OpsEvent::OverviewObservabilityFinished { generation, result })
            },
        );
        self.ops.overview.observability.attach_task(task);
    }

    fn finish_overview_observability(
        &mut self,
        generation: u64,
        result: TuiContextTaskResult<OverviewObservability>,
    ) {
        let (context_id, result, logs) = result.into_parts();
        self.ops.overview.observability.finish(
            generation,
            context_id,
            result.map_err(|error| agent_refresh_error(error, logs)),
        );
    }

    fn apply_overview_input_result(
        &mut self,
        result: OverviewInputResult,
        event_tx: Option<&TuiEventSender>,
    ) -> bool {
        match result {
            OverviewInputResult::Ignored => false,
            OverviewInputResult::Handled => true,
            OverviewInputResult::Action(action) => {
                self.apply_overview_action(action, event_tx);
                true
            }
        }
    }

    fn apply_overview_action(&mut self, action: OverviewAction, event_tx: Option<&TuiEventSender>) {
        match action {
            OverviewAction::OpenItem(item) => self.open_overview_item(item, event_tx),
            OverviewAction::OpenIssue(target) => self.open_overview_issue(target, event_tx),
        }
    }

    fn open_overview_item(&mut self, item: OverviewItem, event_tx: Option<&TuiEventSender>) {
        match item {
            OverviewItem::Agents => self.select_ops_destination(OpsDestination::Agents, event_tx),
            OverviewItem::Oplog => self.select_ops_destination(OpsDestination::Oplog, event_tx),
            OverviewItem::Stream => self.select_ops_destination(OpsDestination::Stream, event_tx),
            OverviewItem::Metrics => self.open_overview_metrics(event_tx),
            OverviewItem::Deployments => {
                self.select_ops_destination(OpsDestination::Deployments, event_tx)
            }
            OverviewItem::Configuration => {
                self.select_ops_destination(OpsDestination::Configuration, event_tx)
            }
            OverviewItem::Issues => {}
        }
    }

    fn open_overview_metrics(&mut self, event_tx: Option<&TuiEventSender>) {
        self.ops.metrics.source = crate::model::local_observability::LocalMetricSource::Agents;
        self.ops.metrics.agent_scope.clear();
        self.ops.metrics.mode = MetricsMode::Dashboard;
        self.ops.metrics.range = metrics::MetricsRange::Minutes15;
        self.ops.metrics.live = true;
        self.ops.select_destination(OpsDestination::Metrics);
        self.reload_metrics(event_tx);
    }

    fn open_overview_issue(
        &mut self,
        target: OverviewIssueTarget,
        event_tx: Option<&TuiEventSender>,
    ) {
        match target {
            OverviewIssueTarget::Deployments => {
                self.ops.open_deployment_history();
                self.refresh_deployments(event_tx);
            }
            OverviewIssueTarget::Metrics => self.open_overview_metrics(event_tx),
            OverviewIssueTarget::Stream => {
                self.select_ops_destination(OpsDestination::Stream, event_tx)
            }
            OverviewIssueTarget::Agents => {
                self.select_ops_destination(OpsDestination::Agents, event_tx)
            }
            OverviewIssueTarget::Configuration => {
                self.select_ops_destination(OpsDestination::Configuration, event_tx)
            }
        }
    }

    fn overview_issues(&self) -> Vec<OverviewIssue> {
        let mut issues = Vec::new();
        if let Some(error) = &self.ops.environment.error {
            issues.push(OverviewIssue {
                title: "Environment lookup failed".to_string(),
                detail: error.clone(),
                target: OverviewIssueTarget::Deployments,
            });
        } else if self
            .ops
            .environment
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.deployment.is_none())
        {
            issues.push(OverviewIssue {
                title: "No active deployment".to_string(),
                detail: "Deploy the application environment before inspecting Agents or telemetry"
                    .to_string(),
                target: OverviewIssueTarget::Deployments,
            });
        }
        if let Some(error) = &self.ops.overview.observability.error {
            issues.push(OverviewIssue {
                title: "Collector is unreachable".to_string(),
                detail: error.clone(),
                target: OverviewIssueTarget::Metrics,
            });
        } else if let Some(snapshot) = &self.ops.overview.observability.value {
            match &snapshot.capability {
                None if self.selected_target.context.uses_local_server => {
                    issues.push(OverviewIssue {
                        title: "Local observability is unavailable".to_string(),
                        detail:
                            "The selected target does not expose the local observability capability"
                                .to_string(),
                        target: OverviewIssueTarget::Metrics,
                    });
                }
                None => {}
                Some(capability)
                    if capability.status
                        != crate::model::local_observability::LocalObservabilityStatus::Ready =>
                {
                    issues.push(OverviewIssue {
                        title: format!("Collector is {:?}", capability.status),
                        detail: capability
                            .message
                            .clone()
                            .unwrap_or_else(|| "No collector diagnostic was provided".to_string()),
                        target: OverviewIssueTarget::Metrics,
                    });
                }
                Some(capability) if capability.discarded_points > 0 => {
                    issues.push(OverviewIssue {
                        title: "Metric points were discarded".to_string(),
                        detail: format!(
                            "{} points were discarded by local retention",
                            capability.discarded_points
                        ),
                        target: OverviewIssueTarget::Metrics,
                    });
                }
                Some(_) => {}
            }
        }
        match &self.ops.stream.status {
            StreamStatus::Failed(error) => issues.push(OverviewIssue {
                title: "Stream failed".to_string(),
                detail: error.clone(),
                target: OverviewIssueTarget::Stream,
            }),
            StreamStatus::Reconnecting { error, .. } => issues.push(OverviewIssue {
                title: "Stream is reconnecting".to_string(),
                detail: error.clone().unwrap_or_else(|| {
                    "The exact-Agent stream connection was interrupted".to_string()
                }),
                target: OverviewIssueTarget::Stream,
            }),
            _ => {}
        }
        if self.ops.stream.server_missed > 0 || self.ops.stream.locally_dropped > 0 {
            issues.push(OverviewIssue {
                title: "Stream events were missed".to_string(),
                detail: format!(
                    "{} server-missed · {} locally dropped",
                    self.ops.stream.server_missed, self.ops.stream.locally_dropped
                ),
                target: OverviewIssueTarget::Stream,
            });
        }
        if let Some(error) = &self.ops.agents.last_error {
            issues.push(OverviewIssue {
                title: "Agent collection refresh failed".to_string(),
                detail: error.clone(),
                target: OverviewIssueTarget::Agents,
            });
        }
        if let Some(error) = self.ops.configuration.current_error() {
            issues.push(OverviewIssue {
                title: "Configuration read failed".to_string(),
                detail: error.to_string(),
                target: OverviewIssueTarget::Configuration,
            });
        }
        issues
    }

    fn open_metrics_range_form(&mut self) {
        self.metrics_range_form = Some(MetricsRangeForm::new(
            self.ops.metrics.range,
            self.ops.metrics.time_range,
        ));
        self.open_transient_mode(InteractionMode::MetricsRange);
    }

    fn handle_metrics_range_key(&mut self, key: KeyEvent, event_tx: Option<&TuiEventSender>) {
        if key.code == KeyCode::Char('x') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_leader();
            return;
        }
        if key.code == KeyCode::Char('p') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_palette(self.palette.scope);
            return;
        }
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.request_quit();
            return;
        }
        if key.code == KeyCode::Char('h') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_help();
            return;
        }

        let Some(form) = self.metrics_range_form.as_mut() else {
            self.close_transient_mode();
            return;
        };
        if form.editing {
            match key.code {
                KeyCode::Esc => form.cancel_edit(),
                KeyCode::Enter => form.finish_edit(),
                KeyCode::Left => form.editor_mut().expect("range editor").move_left(),
                KeyCode::Right => form.editor_mut().expect("range editor").move_right(),
                KeyCode::Home => form.editor_mut().expect("range editor").cursor = 0,
                KeyCode::End => {
                    let editor = form.editor_mut().expect("range editor");
                    editor.cursor = editor.draft.len();
                }
                KeyCode::Backspace => form.editor_mut().expect("range editor").backspace(),
                KeyCode::Delete => form.editor_mut().expect("range editor").delete(),
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    form.editor_mut().expect("range editor").clear()
                }
                KeyCode::Char(character)
                    if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
                {
                    form.editor_mut().expect("range editor").insert(character)
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('c')
                if key.code == KeyCode::Esc || key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.metrics_range_form = None;
                self.close_transient_mode();
            }
            KeyCode::Up | KeyCode::BackTab => form.move_focus(false),
            KeyCode::Down | KeyCode::Tab => form.move_focus(true),
            KeyCode::Left if form.selected_field() == MetricsRangeFormField::Preset => {
                form.cycle_preset(false)
            }
            KeyCode::Right | KeyCode::Char(' ')
                if form.selected_field() == MetricsRangeFormField::Preset =>
            {
                form.cycle_preset(true)
            }
            KeyCode::Enter => match form.selected_field() {
                MetricsRangeFormField::Apply | MetricsRangeFormField::Preset => {
                    self.apply_metrics_range_form(event_tx)
                }
                MetricsRangeFormField::From | MetricsRangeFormField::To => form.begin_edit(),
            },
            _ => {}
        }
    }

    fn apply_metrics_range_form(&mut self, event_tx: Option<&TuiEventSender>) {
        let result = self
            .metrics_range_form
            .as_ref()
            .ok_or_else(|| "The time range form is unavailable".to_string())
            .and_then(|form| {
                if form.custom {
                    parse_metrics_range(&form.from.draft, &form.to.draft).map(MetricsRange::Custom)
                } else {
                    Ok(form.preset)
                }
            });
        let range = match result {
            Ok(range) => range,
            Err(error) => {
                if let Some(form) = self.metrics_range_form.as_mut() {
                    form.error = Some(error);
                }
                return;
            }
        };
        self.ops.metrics.range = range;
        if range.is_custom() {
            self.ops.metrics.live = false;
        }
        self.metrics_range_form = None;
        self.close_transient_mode();
        self.reload_metrics(event_tx);
    }

    fn set_metrics_mode(&mut self, mode: MetricsMode, event_tx: Option<&TuiEventSender>) {
        if self.ops.metrics.mode == mode {
            return;
        }
        self.ops.metrics.mode = mode;
        self.reload_metrics(event_tx);
    }

    fn set_metrics_source(
        &mut self,
        source: crate::model::local_observability::LocalMetricSource,
        event_tx: Option<&TuiEventSender>,
    ) {
        if self.ops.metrics.source == source {
            return;
        }
        self.ops.metrics.source = source;
        self.ops.metrics.selected_family = 0;
        self.ops.metrics.selected_series = 0;
        self.ops.metrics.selected_panel = 0;
        self.reload_metrics(event_tx);
    }

    fn set_metrics_live(&mut self, live: bool, event_tx: Option<&TuiEventSender>) {
        if self.ops.metrics.live == live {
            return;
        }
        if live && self.ops.metrics.range.is_custom() {
            self.ops.metrics.live = false;
            self.open_metrics_range_form();
            if let Some(form) = self.metrics_range_form.as_mut() {
                form.error = Some(
                    "Live refresh requires a relative preset; choose one and Apply".to_string(),
                );
            }
            return;
        }
        self.ops.metrics.live = live;
        if live {
            self.refresh_metrics_live(event_tx);
        }
    }

    fn metrics_query(&self, load: MetricsLoad) -> Option<MetricsQuery> {
        let source = self.ops.metrics.source;
        let agent_ids = (source == crate::model::local_observability::LocalMetricSource::Agents)
            .then(|| {
                self.ops
                    .metrics
                    .agent_scope
                    .iter()
                    .map(|agent| agent.agent_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        Some(MetricsQuery {
            source,
            mode: self.ops.metrics.mode,
            agent_ids,
            selected_family: self.ops.metrics.selected_family_name(),
            selected_series: self.ops.metrics.selected_series_key(),
            selected_series_keys: self.ops.metrics.selected_series_keys.clone(),
            range: self.ops.metrics.range,
            load,
            families_cursor: (load == MetricsLoad::AppendFamilies)
                .then(|| self.ops.metrics.families_next_cursor.clone())
                .flatten(),
            series_cursor: (load == MetricsLoad::AppendSeries)
                .then(|| self.ops.metrics.series_next_cursor.clone())
                .flatten(),
        })
    }

    fn refresh_metrics(&mut self, event_tx: Option<&TuiEventSender>) {
        self.refresh_metrics_with_load(MetricsLoad::Replace, event_tx);
    }

    fn refresh_metrics_live(&mut self, event_tx: Option<&TuiEventSender>) {
        let load = if self.ops.metrics.mode == MetricsMode::Explore
            && !self.ops.metrics.selected_series_keys.is_empty()
        {
            MetricsLoad::Samples
        } else {
            MetricsLoad::Replace
        };
        self.refresh_metrics_with_load(load, event_tx);
    }

    fn refresh_metrics_with_load(&mut self, load: MetricsLoad, event_tx: Option<&TuiEventSender>) {
        if self.ops.metrics.loading {
            return;
        }
        if !self.selected_target.context.uses_local_server {
            self.ops.metrics.error = Some(
                "Metrics are currently available only for the built-in local server".to_string(),
            );
            return;
        }
        let Some(query) = self.metrics_query(load) else {
            self.ops.metrics.error =
                Some("Metrics are available for Agents, individual Agents, and Server".to_string());
            return;
        };
        let Some(event_tx) = event_tx.cloned() else {
            return;
        };
        let Some(context_executor) = self.context_executor.clone() else {
            self.ops.metrics.error = Some("TUI context executor is not available".to_string());
            return;
        };

        self.ops.metrics.generation = self.ops.metrics.generation.saturating_add(1);
        let generation = self.ops.metrics.generation;
        self.ops.metrics.loading = true;
        self.ops.metrics.error = None;
        self.ops.metrics.context_id = Some(context_executor.current_context_id());
        let environment_reference = self.selected_target.environment_reference.clone();
        let auth_presenter = Some(tui_auth_presenter(&event_tx));
        context_executor.spawn(
            event_tx.control(),
            auth_presenter,
            move |launch_context| async move {
                metrics::load(
                    launch_context.context(),
                    environment_reference.as_ref(),
                    query,
                )
                .await
            },
            move |result| TuiEvent::Ops(OpsEvent::MetricsRefreshFinished { generation, result }),
        );
    }

    fn reload_metrics(&mut self, event_tx: Option<&TuiEventSender>) {
        self.ops.metrics.generation = self.ops.metrics.generation.saturating_add(1);
        self.ops.metrics.loading = false;
        self.ops.metrics.notice = None;
        self.ops.metrics.chart_cursor = None;
        self.ops.metrics.time_range = None;
        match self.ops.metrics.mode {
            MetricsMode::Dashboard => self.ops.metrics.dashboard = None,
            MetricsMode::Explore => {
                self.ops.metrics.families.clear();
                self.ops.metrics.series.clear();
                self.ops.metrics.samples.clear();
                self.ops.metrics.series_samples.clear();
                self.ops.metrics.selected_series_keys.clear();
                self.ops.metrics.families_next_cursor = None;
                self.ops.metrics.series_next_cursor = None;
                self.ops.metrics.selected_family = 0;
                self.ops.metrics.selected_series = 0;
            }
        }
        self.refresh_metrics(event_tx);
    }

    fn finish_metrics_refresh(
        &mut self,
        generation: u64,
        result: TuiContextTaskResult<MetricsRefreshPayload>,
    ) {
        if generation != self.ops.metrics.generation {
            return;
        }
        let (context_id, result, logs) = result.into_parts();
        if Some(context_id) != self.ops.metrics.context_id {
            return;
        }
        self.ops.metrics.loading = false;
        match result {
            Ok(payload) => {
                self.ops.metrics.capability = Some(payload.capability);
                self.ops.metrics.source = payload.source;
                self.ops.metrics.mode = payload.mode;
                self.ops.metrics.time_range = Some(payload.time_range);
                match payload.load {
                    MetricsLoad::Replace => {
                        self.ops.metrics.dashboard = payload.dashboard;
                        self.ops.metrics.families = payload.families;
                        self.ops.metrics.series = payload.series;
                        self.ops.metrics.samples = payload.samples;
                        self.ops.metrics.series_samples = payload.series_samples;
                        self.ops.metrics.selected_series_keys = payload.selected_series_keys;
                        self.ops.metrics.families_next_cursor = payload.families_next_cursor;
                        self.ops.metrics.series_next_cursor = payload.series_next_cursor;
                        self.ops.metrics.selected_family = payload.selected_family;
                        self.ops.metrics.selected_series = payload.selected_series;
                    }
                    MetricsLoad::AppendFamilies => {
                        for family in payload.families {
                            if !self
                                .ops
                                .metrics
                                .families
                                .iter()
                                .any(|loaded| loaded.name == family.name)
                            {
                                self.ops.metrics.families.push(family);
                            }
                        }
                        self.ops.metrics.families_next_cursor = payload.families_next_cursor;
                        self.ops.metrics.selected_family = self
                            .ops
                            .metrics
                            .selected_family
                            .min(self.ops.metrics.families.len().saturating_sub(1));
                    }
                    MetricsLoad::SelectFamily => {
                        self.ops.metrics.series = payload.series;
                        self.ops.metrics.samples = payload.samples;
                        self.ops.metrics.series_samples = payload.series_samples;
                        self.ops.metrics.selected_series_keys = payload.selected_series_keys;
                        self.ops.metrics.series_next_cursor = payload.series_next_cursor;
                        self.ops.metrics.selected_series = payload.selected_series;
                    }
                    MetricsLoad::AppendSeries => {
                        let first_new = self.ops.metrics.series.len();
                        for series in payload.series {
                            if !self
                                .ops
                                .metrics
                                .series
                                .iter()
                                .any(|loaded| loaded.series_key == series.series_key)
                            {
                                self.ops.metrics.series.push(series);
                            }
                        }
                        self.ops.metrics.series_next_cursor = payload.series_next_cursor;
                        self.ops.metrics.selected_series =
                            first_new.min(self.ops.metrics.series.len().saturating_sub(1));
                    }
                    MetricsLoad::Samples => {
                        self.ops.metrics.samples = payload.samples;
                        self.ops.metrics.series_samples = payload.series_samples;
                        self.ops.metrics.selected_series_keys = payload.selected_series_keys;
                    }
                }
                self.ops.metrics.error = None;
            }
            Err(error) => self.ops.metrics.error = Some(agent_refresh_error(error, logs)),
        }
    }

    fn invalidate_metrics(&mut self) {
        self.metrics_range_form = None;
        self.ops.metrics = MetricsState {
            generation: self.ops.metrics.generation.saturating_add(1),
            ..MetricsState::default()
        };
    }

    fn move_metrics_selection(&mut self, down: bool, event_tx: Option<&TuiEventSender>) {
        if self.ops.metrics.mode == MetricsMode::Dashboard {
            let panel_count = self
                .ops
                .metrics
                .dashboard
                .as_ref()
                .map(|dashboard| dashboard.panels.len())
                .unwrap_or(0);
            if panel_count == 0 {
                return;
            }
            self.ops.metrics.selected_panel = if down {
                (self.ops.metrics.selected_panel + 1).min(panel_count - 1)
            } else {
                self.ops.metrics.selected_panel.saturating_sub(1)
            };
            self.ops.metrics.chart_cursor = None;
            return;
        }
        match self.ops.metrics.focus {
            MetricsFocus::Families => {
                let last = self.ops.metrics.families.len().saturating_sub(1);
                if down
                    && self.ops.metrics.selected_family == last
                    && self.ops.metrics.families_next_cursor.is_some()
                {
                    self.refresh_metrics_with_load(MetricsLoad::AppendFamilies, event_tx);
                    return;
                }
                let selected = if down {
                    self.ops.metrics.selected_family.saturating_add(1).min(last)
                } else {
                    self.ops.metrics.selected_family.saturating_sub(1)
                };
                self.select_metrics_family(selected, event_tx);
            }
            MetricsFocus::Series => {
                let last = self.ops.metrics.series.len().saturating_sub(1);
                if down
                    && self.ops.metrics.selected_series == last
                    && self.ops.metrics.series_next_cursor.is_some()
                {
                    self.refresh_metrics_with_load(MetricsLoad::AppendSeries, event_tx);
                    return;
                }
                let selected = if down {
                    self.ops.metrics.selected_series.saturating_add(1).min(last)
                } else {
                    self.ops.metrics.selected_series.saturating_sub(1)
                };
                self.select_metrics_series(selected);
            }
            MetricsFocus::Chart => return,
        }
    }

    fn select_metrics_family(&mut self, index: usize, event_tx: Option<&TuiEventSender>) {
        if self.ops.metrics.families.is_empty() {
            return;
        }
        self.ops.metrics.focus = MetricsFocus::Families;
        let selected = index.min(self.ops.metrics.families.len() - 1);
        if selected == self.ops.metrics.selected_family {
            self.ops.metrics.reveal_family_selection();
            return;
        }
        self.ops.metrics.selected_family = selected;
        self.ops.metrics.notice = None;
        self.ops.metrics.chart_cursor = None;
        self.ops.metrics.selected_series = 0;
        self.ops.metrics.series.clear();
        self.ops.metrics.samples.clear();
        self.ops.metrics.series_samples.clear();
        self.ops.metrics.selected_series_keys.clear();
        self.ops.metrics.series_next_cursor = None;
        self.ops.metrics.reveal_family_selection();
        self.ops.metrics.series_first_visible.set(0);
        self.refresh_metrics_with_load(MetricsLoad::SelectFamily, event_tx);
    }

    fn select_metrics_series(&mut self, index: usize) {
        if self.ops.metrics.series.is_empty() {
            return;
        }
        self.ops.metrics.focus = MetricsFocus::Series;
        self.ops.metrics.selected_series = index.min(self.ops.metrics.series.len() - 1);
        self.ops.metrics.reveal_series_selection();
    }

    fn toggle_metrics_series(&mut self, event_tx: Option<&TuiEventSender>) {
        if self.ops.metrics.mode != MetricsMode::Explore
            || self.ops.metrics.focus != MetricsFocus::Series
        {
            return;
        }
        let Some(series_key) = self.ops.metrics.selected_series_key() else {
            return;
        };
        if let Some(index) = self
            .ops
            .metrics
            .selected_series_keys
            .iter()
            .position(|selected| selected == &series_key)
        {
            self.ops.metrics.selected_series_keys.remove(index);
            self.ops.metrics.notice = None;
        } else if self
            .ops
            .metrics
            .selected_series_keys
            .first()
            .and_then(|selected| {
                self.ops
                    .metrics
                    .series
                    .iter()
                    .find(|series| &series.series_key == selected)
            })
            .zip(
                self.ops
                    .metrics
                    .series
                    .iter()
                    .find(|series| series.series_key == series_key),
            )
            .is_some_and(|(selected, candidate)| {
                selected.statistic != candidate.statistic
                    || selected.temporality != candidate.temporality
            })
        {
            self.ops.metrics.notice = Some(
                "Only series with the same statistic and temporality can share a chart".to_string(),
            );
            return;
        } else if self.ops.metrics.selected_series_keys.len() >= MAX_EXPLORE_SERIES {
            self.ops.metrics.notice = Some(format!(
                "Explore overlays are limited to {MAX_EXPLORE_SERIES} compatible series"
            ));
            return;
        } else {
            self.ops.metrics.selected_series_keys.push(series_key);
            self.ops.metrics.notice = None;
        }
        self.ops.metrics.chart_cursor = None;
        self.refresh_metrics_with_load(MetricsLoad::Samples, event_tx);
    }

    fn open_selected_metric_panel(&mut self) {
        let Some(panel_id) = self.ops.metrics.dashboard.as_ref().and_then(|dashboard| {
            dashboard
                .panels
                .get(self.ops.metrics.selected_panel)
                .map(|panel| panel.id.clone())
        }) else {
            return;
        };
        self.ops.metrics.chart_cursor = None;
        self.ops.open_metrics_panel(panel_id);
    }

    fn metrics_chart_inspection_active(&self) -> bool {
        matches!(self.ops.current_route(), OpsRoute::MetricsPanel(_))
            || (matches!(self.ops.current_route(), OpsRoute::Root)
                && self.ops.metrics.mode == MetricsMode::Explore
                && self.ops.metrics.focus == MetricsFocus::Chart)
    }

    fn metrics_chart_timestamps(&self) -> Vec<i64> {
        let mut timestamps: Vec<i64> = match self.ops.current_route() {
            OpsRoute::MetricsPanel(panel_id) => self
                .ops
                .metrics
                .dashboard
                .as_ref()
                .and_then(|dashboard| dashboard.panels.iter().find(|panel| panel.id == *panel_id))
                .into_iter()
                .flat_map(|panel| panel.series.iter())
                .flat_map(|series| series.samples.iter())
                .map(|sample| sample.timestamp_unix_nanos)
                .collect(),
            _ => self
                .ops
                .metrics
                .series_samples
                .iter()
                .flat_map(|series| series.response.samples.iter())
                .map(|sample| sample.timestamp_unix_nanos)
                .collect(),
        };
        timestamps.sort_unstable();
        timestamps.dedup();
        timestamps
    }

    fn move_metrics_chart_cursor(&mut self, right: bool) {
        let timestamps = self.metrics_chart_timestamps();
        if timestamps.is_empty() {
            return;
        }
        let current = self
            .ops
            .metrics
            .chart_cursor
            .unwrap_or(timestamps.len() - 1)
            .min(timestamps.len() - 1);
        self.ops.metrics.chart_cursor = Some(if right {
            current.saturating_add(1).min(timestamps.len() - 1)
        } else {
            current.saturating_sub(1)
        });
    }

    fn open_metric_sample_in_oplog(&mut self, event_tx: Option<&TuiEventSender>) {
        let target = match self.metric_sample_oplog_target() {
            Ok(target) => target,
            Err(message) => {
                self.ops.metrics.notice = Some(message);
                return;
            }
        };
        self.ops.metrics.notice = None;
        let (route, representation) = match target {
            MetricOplogTarget::Exact { agent, index } => (
                OplogRoute {
                    agents: vec![agent.clone()],
                    focus: Some(OplogEntryIdentity { agent, index }),
                    from_unix_nanos: None,
                    to_unix_nanos: None,
                },
                OplogRepresentation::Entries,
            ),
            MetricOplogTarget::Range {
                agent,
                from_unix_nanos,
                to_unix_nanos,
            } => (
                OplogRoute {
                    agents: vec![agent],
                    focus: None,
                    from_unix_nanos: Some(from_unix_nanos),
                    to_unix_nanos: Some(to_unix_nanos),
                },
                OplogRepresentation::Grouped,
            ),
        };
        self.ops.open_oplog(route);
        self.invalidate_oplog();
        self.ops.oplog.representation = representation;
        self.refresh_oplog(event_tx);
    }

    fn metric_sample_oplog_target(&self) -> Result<MetricOplogTarget, String> {
        if self.ops.metrics.source != crate::model::local_observability::LocalMetricSource::Agents {
            return Err("Server metrics do not have Agent Oplog entries".to_string());
        }
        if matches!(self.ops.current_route(), OpsRoute::MetricsPanel(_)) {
            return Err(
                "Dashboard points combine a scope; use Explore to open an exact Agent sample"
                    .to_string(),
            );
        }
        let timestamp = metrics_cursor_timestamp(self, &self.metrics_chart_timestamps())
            .ok_or_else(|| "Select a metric sample before opening Oplog".to_string())?;
        let series = self
            .ops
            .metrics
            .series
            .get(self.ops.metrics.selected_series)
            .ok_or_else(|| "Select an Agent metric series before opening Oplog".to_string())?;
        let agent_id = series
            .agent_id
            .as_deref()
            .ok_or_else(|| "The selected series is not scoped to one Agent".to_string())?;
        let response = self
            .ops
            .metrics
            .series_samples
            .iter()
            .find(|samples| samples.series_key == series.series_key)
            .map(|samples| &samples.response)
            .ok_or_else(|| "The selected series has no loaded samples".to_string())?;
        let sample = response
            .samples
            .iter()
            .find(|sample| sample.timestamp_unix_nanos == timestamp)
            .ok_or_else(|| "The selected series has no value at this chart position".to_string())?;
        let mut matches = self
            .ops
            .agents
            .agents
            .iter()
            .filter(|agent| agent.agent_id == agent_id)
            .map(AgentListItem::identity);
        let agent = matches
            .next()
            .ok_or_else(|| "Load the sample's Agent before opening its Oplog".to_string())?;
        if matches.next().is_some() {
            return Err(
                "The AgentID matches multiple loaded components; narrow the Agent scope first"
                    .to_string(),
            );
        }
        if let Some(index) = sample.source_oplog_index {
            return Ok(MetricOplogTarget::Exact { agent, index });
        }
        let bucket_width = response.bucket_width_unix_nanos.ok_or_else(|| {
            "The selected sample has no exact Oplog source or aggregate time bucket".to_string()
        })?;
        let query_range = self.ops.metrics.time_range.ok_or_else(|| {
            "The loaded metric range is unavailable; refresh before opening Oplog".to_string()
        })?;
        let bucket =
            metric_bucket_range(query_range, bucket_width, timestamp).ok_or_else(|| {
                "The selected aggregate point is outside the loaded metric range".to_string()
            })?;
        Ok(MetricOplogTarget::Range {
            agent,
            from_unix_nanos: bucket.from_unix_nanos,
            to_unix_nanos: bucket.to_unix_nanos,
        })
    }

    fn select_metrics_chart_at(&mut self, x: u16) {
        let Some(area) = self.geometry.region(RegionKind::MetricsChart) else {
            return;
        };
        let timestamps = self.metrics_chart_timestamps();
        if timestamps.is_empty() {
            return;
        }
        let offset = x.saturating_sub(area.x).min(area.width.saturating_sub(1));
        let index = if area.width <= 1 {
            0
        } else {
            let first = timestamps[0] as i128;
            let span = timestamps[timestamps.len() - 1] as i128 - first;
            let target =
                first + span * offset as i128 / area.width.saturating_sub(1).max(1) as i128;
            timestamps
                .iter()
                .enumerate()
                .min_by_key(|(_, timestamp)| (**timestamp as i128 - target).abs())
                .map(|(index, _)| index)
                .unwrap_or(0)
        };
        self.ops.metrics.chart_cursor = Some(index);
        self.ops.metrics.focus = MetricsFocus::Chart;
    }

    fn dev_panel_focused(&self, panel: DevView) -> bool {
        self.active_workspace == Workspace::Dev
            && self.dev_focus == panel
            && self.dev_view_visible(panel)
    }

    fn ops_agents_focused(&self) -> bool {
        self.active_workspace == Workspace::Ops
            && self.ops.active_destination() == OpsDestination::Agents
            && matches!(self.ops.current_route(), OpsRoute::Root)
    }

    fn agents_focused(&self) -> bool {
        self.ops_agents_focused()
    }

    fn ops_document_focused(&self) -> bool {
        self.active_workspace == Workspace::Ops
            && self.ops.active_destination() == OpsDestination::Agents
            && matches!(self.ops.current_route(), OpsRoute::Agent(_))
    }

    fn ops_oplog_focused(&self) -> bool {
        self.active_workspace == Workspace::Ops
            && self.ops.active_destination() == OpsDestination::Oplog
    }

    fn ops_details_requested(&self) -> bool {
        (self.ops_agents_focused() && self.ops.agents.detail_visible)
            || (self.ops_oplog_focused() && self.ops.oplog.details_visible)
    }

    fn ops_layout_id(&self) -> layout::OpsLayoutId {
        match (self.ops.active_destination(), self.ops.current_route()) {
            (OpsDestination::Overview, _) => layout::OpsLayoutId::Overview,
            (OpsDestination::Agents, _) => layout::OpsLayoutId::Agents,
            (OpsDestination::Oplog, _) => layout::OpsLayoutId::Oplog,
            (OpsDestination::Stream, _) => layout::OpsLayoutId::Stream,
            (OpsDestination::Metrics, OpsRoute::Root)
                if self.ops.metrics.mode == MetricsMode::Explore =>
            {
                layout::OpsLayoutId::MetricsExplore
            }
            (OpsDestination::Metrics, _) => layout::OpsLayoutId::MetricsDashboard,
            (OpsDestination::Deployments, OpsRoute::DeploymentHistory) => {
                layout::OpsLayoutId::DeploymentHistory
            }
            (OpsDestination::Deployments, OpsRoute::DeploymentRevision(_)) => {
                layout::OpsLayoutId::DeploymentRevision
            }
            (OpsDestination::Deployments, OpsRoute::DeploymentCompare(_)) => {
                layout::OpsLayoutId::DeploymentCompare
            }
            (OpsDestination::Deployments, _) => layout::OpsLayoutId::Deployments,
            (OpsDestination::Configuration, _) => layout::OpsLayoutId::Configuration,
        }
    }

    fn ops_pane_layout(&self) -> layout::OpsPaneLayoutState {
        self.layout.ops_panes(self.ops_layout_id())
    }

    fn agent_details_open(&self) -> bool {
        let pane_layout = self.ops_pane_layout();
        self.agents_focused()
            && self.ops.agents.detail_visible
            && self
                .agent_details_layout_area()
                .is_none_or(|area| layout::ops_details_visible(area, true, pane_layout.placement))
    }

    fn oplog_details_open(&self) -> bool {
        self.ops_oplog_focused()
            && self.ops.oplog.details_visible
            && self.geometry.region(RegionKind::OpsDetails).is_some()
    }

    fn ops_details_layout_area(&self) -> Option<Rect> {
        let list = self.geometry.region(RegionKind::OpsList)?;
        let details = self.geometry.region(RegionKind::OpsDetails)?;
        let left = list.x.min(details.x);
        let top = list.y.min(details.y);
        let right = list
            .x
            .saturating_add(list.width)
            .max(details.x.saturating_add(details.width));
        let bottom = list
            .y
            .saturating_add(list.height)
            .max(details.y.saturating_add(details.height));
        Some(Rect::new(
            left,
            top,
            right.saturating_sub(left),
            bottom.saturating_sub(top),
        ))
    }

    fn oplog_list_focused(&self) -> bool {
        self.ops_oplog_focused()
            && (!self.oplog_details_open() || self.ops.oplog.focus == OplogFocus::List)
    }

    fn oplog_details_focused(&self) -> bool {
        self.oplog_details_open() && self.ops.oplog.focus == OplogFocus::Details
    }

    fn agent_details_layout_area(&self) -> Option<Rect> {
        let snapshot = self.geometry.snapshot()?;
        if self.ops_agents_focused() {
            Some(snapshot.workspace_body)
        } else {
            None
        }
    }

    fn agent_list_focused(&self) -> bool {
        self.agents_focused()
            && (!self.agent_details_open() || self.ops.agents.focus == AgentOverviewFocus::List)
    }

    fn agent_details_focused(&self) -> bool {
        self.agent_details_open() && self.ops.agents.focus == AgentOverviewFocus::Details
    }

    fn cycle_ops_pane_focus(&mut self) {
        match self.ops.active_destination() {
            OpsDestination::Agents if self.agent_details_open() => {
                self.ops.agents.focus = match self.ops.agents.focus {
                    AgentOverviewFocus::List => AgentOverviewFocus::Details,
                    AgentOverviewFocus::Details => AgentOverviewFocus::List,
                };
                if self.ops.agents.focus == AgentOverviewFocus::Details {
                    self.mode.replace(InteractionMode::Normal);
                }
            }
            OpsDestination::Oplog if self.oplog_details_open() => {
                self.ops.oplog.focus = match self.ops.oplog.focus {
                    OplogFocus::List => OplogFocus::Details,
                    OplogFocus::Details => OplogFocus::List,
                };
                if self.ops.oplog.focus == OplogFocus::Details {
                    self.mode.replace(InteractionMode::Normal);
                }
            }
            OpsDestination::Metrics
                if matches!(self.ops.current_route(), OpsRoute::Root)
                    && self.ops.metrics.mode == MetricsMode::Explore =>
            {
                self.ops.metrics.focus = self.ops.metrics.focus.next()
            }
            OpsDestination::Configuration => self.ops.configuration.cycle_focus(true),
            OpsDestination::Overview
            | OpsDestination::Agents
            | OpsDestination::Metrics
            | OpsDestination::Oplog
            | OpsDestination::Stream
            | OpsDestination::Deployments => {}
        }
    }

    fn context_switch_dev_blockers(
        &self,
        action: &PendingContextSwitchAction,
    ) -> Vec<&'static str> {
        let mut blockers = Vec::new();
        if self.command_is_running() {
            blockers.push("command");
        }
        if self.repl.is_running() {
            blockers.push("repl");
        }
        if self.context_switch_stops_server(action) {
            blockers.push("server");
        }
        if matches!(
            self.ops.ssh.status,
            SshStatus::Connecting | SshStatus::Running
        ) {
            blockers.push("ssh");
        }
        blockers
    }

    fn context_switch_dev_blocker_message(&self) -> Option<String> {
        let blockers = self
            .context_switcher
            .pending_action
            .as_ref()
            .map(|action| self.context_switch_dev_blockers(action))
            .unwrap_or_default();
        if blockers.is_empty() {
            None
        } else {
            Some(format!(
                "Switching context will stop context-bound work: {}",
                blockers.join(", ")
            ))
        }
    }

    fn context_switch_stops_server(&self, action: &PendingContextSwitchAction) -> bool {
        let PendingContextSwitchAction::Switch(request) = action else {
            return false;
        };
        if !self.server.run.is_running() {
            return false;
        }
        let running_identity = self
            .server
            .run
            .server_identity
            .as_ref()
            .unwrap_or(&self.selected_target.server_identity);
        running_identity != &request.server_identity
    }

    fn context_switch_busy(&self) -> bool {
        self.context_switcher.switch_running || self.context_switcher.environment_list_running
    }

    fn context_switch_pending(&self) -> bool {
        self.context_switcher.pending_action.is_some()
            || self.context_switcher.waiting_for_dev_stop
            || self.context_switch_busy()
    }

    fn select_context_picker_row(&mut self, event_tx: Option<&TuiEventSender>) {
        match self.context_switcher.mode {
            ContextPickerStep::Targets => self.select_context_target(event_tx),
            ContextPickerStep::AppEnvironments => self.select_context_app_environment(event_tx),
        }
    }

    fn select_context_target(&mut self, event_tx: Option<&TuiEventSender>) {
        if self.context_switch_busy() {
            return;
        }

        let Some(target) = self.context_switcher.selected_target().cloned() else {
            return;
        };
        if let Some(error) = &target.error {
            self.context_switcher.last_error = Some(error.clone());
            return;
        }
        if target.is_current {
            self.context_switcher.last_error = None;
            return;
        }
        match &target.kind {
            TuiContextTargetKind::ManifestAppContext { .. } => {
                self.request_context_switch_action(
                    PendingContextSwitchAction::Switch(ContextSwitchRequest {
                        global_flags: target.global_flags.clone(),
                        environment_reference: None,
                        server_identity: target.server_identity.clone(),
                        dev_eligible: true,
                    }),
                    event_tx,
                );
            }
            TuiContextTargetKind::ServerTarget { .. } => {
                self.request_context_switch_action(
                    PendingContextSwitchAction::LoadEnvironments { target },
                    event_tx,
                );
            }
            TuiContextTargetKind::Error => {}
        }
    }

    fn select_context_app_environment(&mut self, event_tx: Option<&TuiEventSender>) {
        if self.context_switch_busy() {
            return;
        }

        let Some(target) = self.context_switcher.selected_app_environment().cloned() else {
            return;
        };
        if let Some(error) = &target.error {
            self.context_switcher.last_error = Some(error.clone());
            return;
        }
        if target.is_current {
            self.context_switcher.last_error = None;
            return;
        }

        self.request_context_switch_action(
            PendingContextSwitchAction::Switch(ContextSwitchRequest {
                global_flags: target.server_flags.clone(),
                environment_reference: target.environment_reference.clone(),
                server_identity: target.server_identity.clone(),
                dev_eligible: target.dev_eligible,
            }),
            event_tx,
        );
    }

    fn request_context_switch_action(
        &mut self,
        action: PendingContextSwitchAction,
        event_tx: Option<&TuiEventSender>,
    ) {
        self.close_ops_for_context_switch();
        self.context_switcher.last_error = None;
        if self.context_switch_dev_blockers(&action).is_empty() {
            self.start_context_switch_action(action, event_tx);
        } else {
            self.context_switcher.pending_action = Some(action);
            self.context_switcher.waiting_for_dev_stop = false;
            self.mode.push(InteractionMode::ContextSwitchConfirm);
        }
    }

    fn confirm_context_switch(&mut self, event_tx: Option<&TuiEventSender>) {
        if self.context_switcher.pending_action.is_none() {
            self.close_transient_mode();
            return;
        }
        self.close_ops_for_context_switch();
        let action = self
            .context_switcher
            .pending_action
            .as_ref()
            .expect("pending context switch")
            .clone();
        self.request_dev_stop_for_context_switch(&action);
        self.context_switcher.waiting_for_dev_stop = true;
        self.resume_pending_context_switch_if_ready(event_tx);
    }

    fn start_context_switch_action(
        &mut self,
        action: PendingContextSwitchAction,
        event_tx: Option<&TuiEventSender>,
    ) {
        match action {
            PendingContextSwitchAction::Switch(request) => {
                self.start_context_switch(request, event_tx)
            }
            PendingContextSwitchAction::LoadEnvironments { target } => {
                self.start_context_environment_list(target, event_tx)
            }
        }
    }

    fn resume_pending_context_switch_if_ready(&mut self, event_tx: Option<&TuiEventSender>) {
        let blockers_remain = self
            .context_switcher
            .pending_action
            .as_ref()
            .is_some_and(|action| !self.context_switch_dev_blockers(action).is_empty());
        if !self.context_switcher.waiting_for_dev_stop || blockers_remain {
            return;
        }
        self.context_switcher.waiting_for_dev_stop = false;
        if let Some(action) = self.context_switcher.pending_action.take() {
            self.mode.replace(InteractionMode::ContextPicker);
            self.start_context_switch_action(action, event_tx);
        } else {
            self.mode.replace(InteractionMode::ContextPicker);
        }
    }

    fn close_ops_for_context_switch(&mut self) {
        self.ops.agents.refresh_running = false;
        self.ops.agents.refresh_context_id = None;
        self.ops.agents.refresh_generation += 1;
    }

    fn request_dev_stop_for_context_switch(&mut self, action: &PendingContextSwitchAction) {
        if self.command_is_running() {
            self.cancel_or_force_kill_command();
        }
        if self.repl.is_running() {
            self.stop_repl();
        }
        if self.context_switch_stops_server(action) {
            self.stop_server();
        }
        if matches!(
            self.ops.ssh.status,
            SshStatus::Connecting | SshStatus::Running
        ) {
            self.ops.ssh.reset();
        }
    }

    fn cancel_context_environment_list(&mut self) {
        self.context_switcher.environment_list_running = false;
        self.context_switcher.stop_environment_list_spinner();
        self.context_switcher.generation += 1;
        self.context_switcher.pending_key = None;
        self.context_switcher.last_error = None;
        self.context_switcher.show_targets();
    }

    fn handle_context_environment_list_tick(&mut self, generation: u64) {
        if generation == self.context_switcher.generation
            && self.context_switcher.environment_list_running
        {
            self.context_switcher.environment_list_spinner_frame = self
                .context_switcher
                .environment_list_spinner_frame
                .wrapping_add(1);
        }
    }

    fn start_context_switch(
        &mut self,
        request: ContextSwitchRequest,
        event_tx: Option<&TuiEventSender>,
    ) {
        let Some(event_tx) = event_tx.cloned() else {
            return;
        };
        let Some(context_executor) = self.context_executor.clone() else {
            self.context_switcher.last_error =
                Some("TUI context executor is not available".to_string());
            return;
        };

        self.context_switcher.generation += 1;
        self.context_switcher.switch_running = true;
        self.context_switcher.pending_key = request
            .environment_reference
            .as_ref()
            .map(ToString::to_string)
            .or_else(|| Some("context".to_string()));
        self.context_switcher.last_error = None;
        let generation = self.context_switcher.generation;
        let auth_presenter = Some(tui_auth_presenter(&event_tx));
        context_executor.spawn(
            event_tx.control(),
            auth_presenter,
            move |_launch_context| async move {
                Context::new(request.global_flags.clone(), Some(Output::Captured))
                    .await
                    .map(|context| ContextSwitchResult {
                        context: Arc::new(context),
                        request,
                    })
            },
            move |result| TuiEvent::ContextSwitchFinished { generation, result },
        );
    }

    fn start_context_environment_list(
        &mut self,
        target: TuiContextTarget,
        event_tx: Option<&TuiEventSender>,
    ) {
        let Some(event_tx) = event_tx.cloned() else {
            return;
        };
        let Some(context_executor) = self.context_executor.clone() else {
            self.context_switcher.last_error =
                Some("TUI context executor is not available".to_string());
            return;
        };

        self.context_switcher.generation += 1;
        self.context_switcher.environment_list_running = true;
        self.context_switcher.environment_list_spinner_frame = 0;
        self.context_switcher.pending_key = Some(target.key.clone());
        self.context_switcher.last_error = None;
        let generation = self.context_switcher.generation;
        let server_key = target.key.clone();
        let stop = Arc::new(AtomicBool::new(false));
        spawn_context_environment_list_spinner(generation, event_tx.clone(), stop.clone());
        self.context_switcher.environment_list_spinner_stop = Some(stop);
        let auth_presenter = Some(tui_auth_presenter(&event_tx));
        context_executor.spawn(
            event_tx.control(),
            auth_presenter,
            move |_launch_context| async move {
                let context = Arc::new(
                    Context::new(target.global_flags.clone(), Some(Output::Captured)).await?,
                );
                let environments = context
                    .environment_handler()
                    .list_visible_environment_details()
                    .await?;
                Ok(environments)
            },
            move |result| TuiEvent::ContextEnvironmentListFinished {
                generation,
                server_key,
                result,
            },
        );
    }

    fn finish_context_switch(
        &mut self,
        generation: u64,
        result: TuiContextTaskResult<ContextSwitchResult>,
        event_tx: &TuiEventSender,
    ) {
        if generation != self.context_switcher.generation {
            return;
        }
        self.context_switcher.switch_running = false;
        let (_, result, logs) = result.into_parts();
        match result {
            Ok(result) => {
                let Some(context_executor) = self.context_executor.as_ref() else {
                    self.context_switcher.last_error =
                        Some("TUI context executor is not available".to_string());
                    return;
                };
                context_executor.select_context(result.context.clone());
                let context = TuiContextInfo::from_selected(
                    result.context.as_ref(),
                    result.request.environment_reference.as_ref(),
                    result.request.dev_eligible,
                );
                self.selected_target = SelectedTarget {
                    context,
                    cli_args: context_args_from_flags(&result.request.global_flags),
                    environment_reference: result.request.environment_reference,
                    server_identity: result.request.server_identity,
                };
                self.refresh_context_target_markers();
                self.reset_agents_for_context_switch();
                self.invalidate_ops_environment();
                self.ops.overview.reset();
                self.invalidate_metrics();
                self.invalidate_oplog();
                self.invalidate_configuration();
                self.ops.deployments.reset();
                self.ops.stream.reset();
                self.ops.ssh.reset();
                self.ops.reset_routes();
                self.context_switcher.last_error = None;
                self.restore_default_mode();
                if self.active_workspace == Workspace::Ops {
                    self.refresh_active_ops_destination(Some(event_tx));
                }
            }
            Err(error) => {
                self.context_switcher.last_error = Some(agent_refresh_error(error, logs));
            }
        }
    }

    fn finish_context_environment_list(
        &mut self,
        generation: u64,
        server_key: String,
        result: TuiContextTaskResult<Vec<EnvironmentWithDetails>>,
    ) {
        if generation != self.context_switcher.generation {
            return;
        }
        self.context_switcher.environment_list_running = false;
        self.context_switcher.stop_environment_list_spinner();
        let (_, result, logs) = result.into_parts();
        match result {
            Ok(environments) => {
                let Some(server_target) = self
                    .context_switcher
                    .targets
                    .iter()
                    .find(|target| target.key == server_key)
                    .cloned()
                else {
                    self.context_switcher.last_error =
                        Some("selected server target no longer exists".to_string());
                    return;
                };
                let app_environments = app_environment_targets_from_details(
                    &server_target,
                    environments,
                    &self.selected_target.context,
                    &self.selected_target.server_identity,
                );
                self.context_switcher
                    .show_app_environments(server_key, app_environments);
                self.context_switcher.last_error = None;
            }
            Err(error) => {
                self.context_switcher.last_error = Some(agent_refresh_error(error, logs));
            }
        }
    }

    fn reset_agents_for_context_switch(&mut self) {
        self.ops.agents.reset_selection();
        self.ops.agents.included.clear();
        self.ops.agents.dataset_scope = AgentDatasetScope::All;
        self.ops.agents.dataset_filter = None;
        self.ops.agents.query.clear();
        self.ops.agents.query_scope = AgentQueryScope::AgentId;
        self.ops.agents.focus = AgentOverviewFocus::List;
        self.ops.agents.details_scroll = 0;
        self.ops.agents.last_error = None;
        self.ops.agents.metadata_error = None;
        self.ops.agents.agents.clear();
        self.ops.agents.agent_types.clear();
        self.ops.agents.paging.reset();
        self.ops.agents.stop_refresh_spinner();
        self.ops.agents.refresh_running = false;
        self.ops.agents.refresh_context_id = None;
        self.ops.agents.refresh_generation += 1;
    }

    fn refresh_context_target_markers(&mut self) {
        let context = self.selected_target.context.clone();
        let server_identity = self.selected_target.server_identity.clone();
        for target in &mut self.context_switcher.targets {
            target.is_current = target_matches_selected_context(target, &context, &server_identity);
        }
        for target in &mut self.context_switcher.app_environments {
            target.is_current = target.app.as_deref() == Some(context.application.as_str())
                && target.environment.as_deref() == Some(context.environment.as_str())
                && target.server_identity == server_identity;
        }
    }

    fn local_server_unavailable(&self) -> bool {
        !self.server.available
    }

    fn dev_context_unavailable(&self) -> bool {
        !self.selected_target.context.dev_eligible
    }

    fn select_next_agent(&mut self) {
        let count = self.filtered_agents().len();
        if count > 0 {
            self.ops.agents.selected = (self.ops.agents.selected + 1).min(count - 1);
            self.ops.agents.table.selected = self.ops.agents.selected;
            self.ops.agents.details_scroll = 0;
            self.ops.agents.reveal_selection(count);
        }
    }

    fn select_previous_agent(&mut self) {
        self.ops.agents.selected = self.ops.agents.selected.saturating_sub(1);
        self.ops.agents.table.selected = self.ops.agents.selected;
        self.ops.agents.details_scroll = 0;
        self.ops
            .agents
            .reveal_selection(self.filtered_agents().len());
    }

    fn select_next_agent_page(&mut self) {
        let count = self.filtered_agents().len();
        if count > 0 {
            self.ops.agents.selected = self.ops.agents.selected.saturating_add(10).min(count - 1);
            self.ops.agents.table.selected = self.ops.agents.selected;
            self.ops.agents.details_scroll = 0;
            self.ops.agents.reveal_selection(count);
        }
    }

    fn select_previous_agent_page(&mut self) {
        self.ops.agents.selected = self.ops.agents.selected.saturating_sub(10);
        self.ops.agents.table.selected = self.ops.agents.selected;
        self.ops.agents.details_scroll = 0;
        self.ops
            .agents
            .reveal_selection(self.filtered_agents().len());
    }

    fn scroll_agent_list(&mut self, amount: usize, up: bool) {
        let count = self.filtered_agents().len();
        if count == 0 {
            return;
        }
        self.ops.agents.selected = if up {
            self.ops.agents.selected.saturating_sub(amount)
        } else {
            self.ops
                .agents
                .selected
                .saturating_add(amount)
                .min(count.saturating_sub(1))
        };
        self.ops.agents.table.selected = self.ops.agents.selected;
        self.ops.agents.details_scroll = 0;
        self.ops.agents.reveal_selection(count);
    }

    fn select_first_agent(&mut self) {
        self.ops.agents.reset_selection();
    }

    fn select_last_agent(&mut self) {
        self.ops.agents.selected = self.filtered_agents().len().saturating_sub(1);
        self.ops.agents.table.selected = self.ops.agents.selected;
        self.ops.agents.details_scroll = 0;
        self.ops
            .agents
            .reveal_selection(self.filtered_agents().len());
    }

    fn include_filtered_agents(&mut self) {
        let identities = self
            .filtered_agents()
            .into_iter()
            .map(AgentListItem::identity)
            .collect::<Vec<_>>();
        self.ops.agents.included.extend(identities);
    }

    fn exclude_filtered_agents(&mut self) {
        let identities = self
            .filtered_agents()
            .into_iter()
            .map(AgentListItem::identity)
            .collect::<Vec<_>>();
        for identity in identities {
            self.ops.agents.included.remove(&identity);
        }
    }

    fn open_agent_dataset_filter(&mut self) {
        self.ops.agents.open_dataset_filter();
        self.mode.replace(InteractionMode::AgentDatasetFilter);
    }

    fn reset_agent_dataset(&mut self) {
        self.ops.agents.invalidate_refresh();
        self.ops.agents.reset_selection();
        self.ops.agents.paging.reset();
        self.ops.agents.agents.clear();
        self.ops.agents.last_error = None;
    }

    fn toggle_agent_details(&mut self) {
        self.ops.agents.detail_visible = !self.ops.agents.detail_visible;
        if !self.ops.agents.detail_visible {
            self.ops.agents.focus = AgentOverviewFocus::List;
        }
    }

    fn scroll_agent_details_up(&mut self, amount: usize) {
        self.ops.agents.details_scroll = self.ops.agents.details_scroll.saturating_sub(amount);
    }

    fn scroll_agent_details_down(&mut self, amount: usize) {
        self.ops.agents.details_scroll = self.ops.agents.details_scroll.saturating_add(amount);
        self.ops.agents.clamp_details_scroll();
    }

    fn scroll_agent_details_bottom(&mut self) {
        self.ops.agents.details_scroll = self
            .ops
            .agents
            .details_content_height
            .get()
            .saturating_sub(self.ops.agents.details_viewport_height.get());
    }

    fn toggle_selected_agent(&mut self) {
        let identity = {
            let filtered = self.filtered_agents();
            filtered
                .get(self.ops.agents.selected)
                .map(|agent| agent.identity())
        };
        let Some(identity) = identity else {
            return;
        };
        if !self.ops.agents.included.remove(&identity) {
            self.ops.agents.included.insert(identity);
        }
    }

    fn filtered_agents(&self) -> Vec<&AgentListItem> {
        self.ops.agents.filtered_agents()
    }

    fn refresh_agents(&mut self, event_tx: Option<&TuiEventSender>) {
        self.start_agent_refresh(event_tx, false);
    }

    fn load_more_agents(&mut self, event_tx: Option<&TuiEventSender>) {
        if self.ops.agents.has_more() {
            self.start_agent_refresh(event_tx, true);
        }
    }

    fn start_agent_refresh(&mut self, event_tx: Option<&TuiEventSender>, append: bool) {
        if self.context_switch_pending() {
            return;
        }
        if self.ops.agents.refresh_running {
            return;
        }

        let Some(event_tx) = event_tx.cloned() else {
            return;
        };
        let Some(context_executor) = self.context_executor.clone() else {
            self.ops.agents.last_error = Some("TUI context executor is not available".to_string());
            return;
        };

        self.ops.agents.refresh_generation += 1;
        let generation = self.ops.agents.refresh_generation;
        self.ops.agents.refresh_running = true;
        self.ops.agents.refresh_append = append;
        self.ops.agents.refresh_spinner_frame = 0;
        self.ops.agents.stop_refresh_spinner();
        let spinner_stop = Arc::new(AtomicBool::new(false));
        spawn_agent_refresh_spinner(generation, event_tx.clone(), spinner_stop.clone());
        self.ops.agents.refresh_spinner_stop = Some(spinner_stop);
        self.ops.agents.last_error = None;
        self.ops.agents.refresh_context_id = Some(context_executor.current_context_id());
        self.ops.agents.refresh_context_label = Some(self.selected_target.context.short_label());
        let mode = self.ops.agents.mode;
        let environment_reference = self.selected_target.environment_reference.clone();
        let dataset_scope = self.ops.agents.dataset_scope.clone();
        let page_cursor = append.then(|| AgentListPageCursor {
            components: self.ops.agents.paging.cursors().clone(),
        });
        let max_count = self.ops.agents.paging.request_limit(append);
        let auth_presenter = Some(tui_auth_presenter(&event_tx));
        context_executor.spawn(
            event_tx.control(),
            auth_presenter,
            move |launch_context| async move {
                let (component_name, agent_type_name) = match &dataset_scope {
                    AgentDatasetScope::All => (None, None),
                    AgentDatasetScope::Component(component) => (
                        Some(golem_common::model::component::ComponentName(
                            component.clone(),
                        )),
                        None,
                    ),
                    AgentDatasetScope::AgentType { agent_type, .. } => (
                        None,
                        Some(golem_common::model::agent::AgentTypeName(
                            agent_type.clone(),
                        )),
                    ),
                };
                let request = AgentListRequest {
                    mode: mode.agent_list_mode(),
                    stable_sort: true,
                    environment_reference: environment_reference.clone(),
                    component_name,
                    agent_type_name,
                    page_cursor,
                    max_count: Some(max_count),
                    ..AgentListRequest::default()
                };
                let context = launch_context.context();
                let page = context.agent_handler().list_agent_metadata(request).await?;
                let agents = page.response.masked(context.masking_config())?;
                let agent_types = if append {
                    None
                } else {
                    let result = async {
                        let environment = context
                            .environment_handler()
                            .resolve_opt_environment_reference_read_only(
                                EnvironmentResolveMode::Any,
                                environment_reference.as_ref(),
                            )
                            .await?;
                        context.app_handler().list_agent_types(&environment).await
                    }
                    .await
                    .map_err(|error| format!("{error:#}"));
                    Some(result)
                };
                Ok(AgentRefreshPayload {
                    agents,
                    cursor: page.cursor,
                    agent_types,
                })
            },
            move |result| {
                TuiEvent::Ops(OpsEvent::AgentRefreshFinished {
                    generation,
                    append,
                    result,
                })
            },
        );
    }

    fn finish_agent_refresh(
        &mut self,
        generation: u64,
        append: bool,
        result: TuiContextTaskResult<AgentRefreshPayload>,
    ) {
        if generation != self.ops.agents.refresh_generation {
            return;
        }

        let (context_id, result, logs) = result.into_parts();
        if Some(context_id) != self.ops.agents.refresh_context_id {
            return;
        }

        self.ops.agents.stop_refresh_spinner();
        self.ops.agents.refresh_running = false;
        match result {
            Ok(payload) => {
                let selected_identity = self
                    .filtered_agents()
                    .get(self.ops.agents.selected)
                    .map(|agent| agent.identity());
                let cursors = payload.cursor.components;
                let mut items = agents::items_from_metadata_response(payload.agents);
                if append {
                    let mut seen = self
                        .ops
                        .agents
                        .agents
                        .iter()
                        .map(AgentListItem::identity)
                        .collect::<HashSet<_>>();
                    self.ops.agents.agents.extend(
                        items
                            .drain(..)
                            .filter(|agent| seen.insert(agent.identity())),
                    );
                    self.ops.agents.agents.sort_by(|left, right| {
                        left.component
                            .cmp(&right.component)
                            .then_with(|| left.agent_id.cmp(&right.agent_id))
                    });
                } else {
                    self.ops.agents.agents = items;
                }
                self.ops.agents.paging.finish_request(append, cursors);
                if let Some(agent_types) = payload.agent_types {
                    match agent_types {
                        Ok(agent_types) => {
                            self.ops.agents.agent_types = agent_types
                                .into_iter()
                                .filter_map(|agent_type| {
                                    let key = (
                                        agent_type.implemented_by.component_name.clone(),
                                        agent_type.agent_type.type_name.0.clone(),
                                    );
                                    serde_json::to_value(agent_type)
                                        .ok()
                                        .map(|value| (key, value))
                                })
                                .collect();
                            self.ops.agents.metadata_error = None;
                        }
                        Err(error) => self.ops.agents.metadata_error = Some(plain_tui_text(&error)),
                    }
                }
                self.ops.agents.last_error = None;
                if let Some(selected_identity) = selected_identity {
                    self.ops.agents.selected = self
                        .filtered_agents()
                        .iter()
                        .position(|agent| agent.identity() == selected_identity)
                        .unwrap_or(self.ops.agents.selected);
                }
                self.ops.agents.clamp_selection();
                self.ops.agents.clamp_details_scroll();
            }
            Err(error) => {
                self.ops.agents.last_error = Some(agent_refresh_error(error, logs));
            }
        }
    }

    fn refresh_ops_environment(&mut self, event_tx: Option<&TuiEventSender>) {
        if self.context_switch_pending() || self.ops.environment.loading {
            return;
        }
        let Some(event_tx) = event_tx.cloned() else {
            return;
        };
        let Some(context_executor) = self.context_executor.clone() else {
            self.ops.environment.error = Some("TUI context executor is not available".to_string());
            return;
        };

        self.ops.environment.generation = self.ops.environment.generation.saturating_add(1);
        let generation = self.ops.environment.generation;
        self.ops.environment.context_id = Some(context_executor.current_context_id());
        self.ops.environment.loading = true;
        self.ops.environment.error = None;
        let environment_reference = self.selected_target.environment_reference.clone();
        let auth_presenter = Some(tui_auth_presenter(&event_tx));
        context_executor.spawn(
            event_tx.control(),
            auth_presenter,
            move |launch_context| async move {
                let context = launch_context.context();
                let environment = context
                    .environment_handler()
                    .resolve_opt_environment_reference_read_only(
                        EnvironmentResolveMode::Any,
                        environment_reference.as_ref(),
                    )
                    .await?;
                Ok(ops_environment_snapshot(environment))
            },
            move |result| {
                TuiEvent::Ops(OpsEvent::EnvironmentRefreshFinished { generation, result })
            },
        );
    }

    fn refresh_deployment_history(&mut self, event_tx: Option<&TuiEventSender>) {
        let Some(event_tx) = event_tx.cloned() else {
            return;
        };
        let Some(context_executor) = self.context_executor.clone() else {
            self.ops.deployments.error = Some("TUI context executor is not available".to_string());
            return;
        };
        let context_id = context_executor.current_context_id();
        let generation = self.ops.deployments.begin(context_id);
        let environment_reference = self.selected_target.environment_reference.clone();
        let auth_presenter = Some(tui_auth_presenter(&event_tx));
        let task = context_executor.spawn(
            event_tx.control(),
            auth_presenter,
            move |launch_context| async move {
                deployments::load_history(launch_context.into_context(), environment_reference)
                    .await
            },
            move |result| {
                TuiEvent::Ops(OpsEvent::DeploymentsRefreshFinished { generation, result })
            },
        );
        self.ops.deployments.attach_task(task);
    }

    fn refresh_deployments(&mut self, event_tx: Option<&TuiEventSender>) {
        self.refresh_ops_environment(event_tx);
        match self.ops.current_route().clone() {
            OpsRoute::DeploymentRevision(revision) => {
                self.ops.deployments.details.remove(&revision);
                self.load_deployment_revisions(vec![revision], event_tx);
            }
            OpsRoute::DeploymentCompare(route) => {
                self.ops.deployments.details.remove(&route.base_revision);
                self.ops.deployments.details.remove(&route.target_revision);
                self.load_deployment_revisions(
                    vec![route.base_revision, route.target_revision],
                    event_tx,
                );
            }
            _ => self.refresh_deployment_history(event_tx),
        }
    }

    fn load_deployment_revisions(
        &mut self,
        revisions: Vec<u64>,
        event_tx: Option<&TuiEventSender>,
    ) {
        let revisions = revisions
            .into_iter()
            .filter(|revision| !self.ops.deployments.details.contains_key(revision))
            .collect::<Vec<_>>();
        if revisions.is_empty() {
            return;
        }
        let Some(event_tx) = event_tx.cloned() else {
            return;
        };
        let Some(context_executor) = self.context_executor.clone() else {
            self.ops.deployments.error = Some("TUI context executor is not available".to_string());
            return;
        };
        let context_id = context_executor.current_context_id();
        let generation = self.ops.deployments.begin(context_id);
        let environment_reference = self.selected_target.environment_reference.clone();
        let auth_presenter = Some(tui_auth_presenter(&event_tx));
        let task = context_executor.spawn(
            event_tx.control(),
            auth_presenter,
            move |launch_context| async move {
                deployments::load_revisions(
                    launch_context.into_context(),
                    environment_reference,
                    revisions,
                )
                .await
            },
            move |result| {
                TuiEvent::Ops(OpsEvent::DeploymentsRefreshFinished { generation, result })
            },
        );
        self.ops.deployments.attach_task(task);
    }

    fn deployment_history_visible_len(&self) -> usize {
        match self.ops.current_route() {
            OpsRoute::Root => self.ops.deployments.history.len().min(RECENT_LIMIT),
            OpsRoute::DeploymentHistory => self.ops.deployments.history.len(),
            _ => 0,
        }
    }

    fn move_deployment_selection(&mut self, forward: bool) {
        let visible = self.deployment_history_visible_len();
        self.ops.deployments.selected =
            self.ops.deployments.selected.min(visible.saturating_sub(1));
        if forward {
            self.ops.deployments.select_next(visible);
        } else {
            self.ops.deployments.select_previous(visible);
        }
    }

    fn open_selected_deployment(&mut self, event_tx: Option<&TuiEventSender>) {
        let visible = self.deployment_history_visible_len();
        self.ops.deployments.selected =
            self.ops.deployments.selected.min(visible.saturating_sub(1));
        let Some(revision) = self
            .ops
            .deployments
            .history
            .get(self.ops.deployments.selected)
            .map(|record| record.revision)
        else {
            return;
        };
        self.ops.open_deployment_revision(revision);
        self.ops.deployments.scroll = 0;
        self.load_deployment_revisions(vec![revision], event_tx);
    }

    fn compare_deployment_with_predecessor(&mut self, event_tx: Option<&TuiEventSender>) {
        let OpsRoute::DeploymentRevision(target) = self.ops.current_route() else {
            return;
        };
        let target = *target;
        let Some(base) = self.ops.deployments.predecessor(target) else {
            return;
        };
        self.ops.open_deployment_compare(base, target);
        self.ops.deployments.selected_change = 0;
        self.ops.deployments.table_first_visible.set(0);
        self.load_deployment_revisions(vec![base, target], event_tx);
    }

    fn move_deployment_change_selection(&mut self, forward: bool) {
        let OpsRoute::DeploymentCompare(route) = self.ops.current_route() else {
            return;
        };
        let count = self
            .ops
            .deployments
            .changes(route.base_revision, route.target_revision)
            .map_or(0, |changes| changes.len());
        if forward {
            self.ops.deployments.selected_change = self
                .ops
                .deployments
                .selected_change
                .saturating_add(1)
                .min(count.saturating_sub(1));
        } else {
            self.ops.deployments.selected_change =
                self.ops.deployments.selected_change.saturating_sub(1);
        }
    }

    fn toggle_deployment_compare_focus(&mut self) {
        let Some(route) = self.ops.deployment_compare_mut() else {
            return;
        };
        route.focus = match route.focus {
            DeploymentCompareFocus::Base => DeploymentCompareFocus::Target,
            DeploymentCompareFocus::Target => DeploymentCompareFocus::Base,
        };
    }

    fn move_deployment_compare_revision(&mut self, newer: bool, event_tx: Option<&TuiEventSender>) {
        let OpsRoute::DeploymentCompare(current) = self.ops.current_route().clone() else {
            return;
        };
        let revision = match current.focus {
            DeploymentCompareFocus::Base => current.base_revision,
            DeploymentCompareFocus::Target => current.target_revision,
        };
        let Some(index) = self
            .ops
            .deployments
            .history
            .iter()
            .position(|record| record.revision == revision)
        else {
            return;
        };
        let next_index = if newer {
            index.saturating_sub(1)
        } else {
            index
                .saturating_add(1)
                .min(self.ops.deployments.history.len().saturating_sub(1))
        };
        let Some(next_revision) = self
            .ops
            .deployments
            .history
            .get(next_index)
            .map(|record| record.revision)
        else {
            return;
        };
        let Some(route) = self.ops.deployment_compare_mut() else {
            return;
        };
        match route.focus {
            DeploymentCompareFocus::Base => route.base_revision = next_revision,
            DeploymentCompareFocus::Target => route.target_revision = next_revision,
        }
        let revisions = vec![route.base_revision, route.target_revision];
        self.ops.deployments.selected_change = 0;
        self.ops.deployments.table_first_visible.set(0);
        self.load_deployment_revisions(revisions, event_tx);
    }

    fn finish_ops_environment_refresh(
        &mut self,
        generation: u64,
        result: TuiContextTaskResult<OpsEnvironmentSnapshot>,
    ) {
        if generation != self.ops.environment.generation {
            return;
        }
        let (context_id, result, logs) = result.into_parts();
        if Some(context_id) != self.ops.environment.context_id {
            return;
        }
        self.ops.environment.loading = false;
        match result {
            Ok(snapshot) => {
                self.ops.environment.snapshot = Some(snapshot);
                self.ops.environment.error = None;
            }
            Err(error) => {
                self.ops.environment.error = Some(agent_refresh_error(error, logs));
            }
        }
    }

    fn invalidate_ops_environment(&mut self) {
        self.ops.environment.generation = self.ops.environment.generation.saturating_add(1);
        self.ops.environment.context_id = None;
        self.ops.environment.loading = false;
        self.ops.environment.snapshot = None;
        self.ops.environment.error = None;
    }

    fn toggle_agent_auto_refresh(&mut self, event_tx: Option<&TuiEventSender>) {
        self.ops.agents.auto_refresh = !self.ops.agents.auto_refresh;
        if self.ops.agents.auto_refresh {
            if self.ops.agents.auto_refresh_stop.is_none() {
                if let Some(event_tx) = event_tx.cloned() {
                    let stop = Arc::new(AtomicBool::new(false));
                    spawn_agent_auto_refresh(event_tx, stop.clone());
                    self.ops.agents.auto_refresh_stop = Some(stop);
                }
            }
            self.refresh_agents(event_tx);
        } else if let Some(stop) = self.ops.agents.auto_refresh_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }

    fn cycle_agent_mode(&mut self, event_tx: Option<&TuiEventSender>) {
        self.ops.agents.mode = self.ops.agents.mode.next();
        self.reset_agent_dataset();
        self.refresh_agents(event_tx);
    }

    fn handle_terminal_input_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Char('x') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.mode.replace(InteractionMode::Normal);
            return;
        }

        let Some(target) = self.focused_nested_cli_target() else {
            self.mode.replace(InteractionMode::Normal);
            return;
        };
        if let Some(bytes) = encode_key_for_pty(key) {
            self.write_terminal_input(target, &bytes);
        }
    }

    fn write_terminal_input(&mut self, target: NestedCliTarget, bytes: &[u8]) {
        let result = match target {
            NestedCliTarget::Command => self
                .command_run
                .as_mut()
                .and_then(|run| run.runtime.as_mut())
                .map(|runtime| runtime.write_all(bytes)),
            NestedCliTarget::Server => self
                .server
                .run
                .runtime
                .as_mut()
                .map(|runtime| runtime.write_all(bytes)),
            NestedCliTarget::Repl => self
                .repl
                .run
                .runtime
                .as_mut()
                .map(|runtime| runtime.write_all(bytes)),
        };
        let Some(Err(error)) = result else {
            return;
        };
        let message = format!("failed to send input: {error:#}");
        match target {
            NestedCliTarget::Command => self.append_local_command_line(message),
            NestedCliTarget::Server => self.server.run.terminal.feed_local_line(message),
            NestedCliTarget::Repl => self.repl.run.last_error = Some(message),
        }
    }

    fn open_command_form(&mut self, kind: CommandKind) {
        let key = self.selected_target.context.short_label();
        let values = self
            .command_form_memory
            .get(&key)
            .cloned()
            .unwrap_or_default();
        self.command_form = Some(CommandReviewForm::new(kind, values));
        self.mode.replace(InteractionMode::CommandForm);
    }

    fn handle_command_form_key(&mut self, key: KeyEvent, event_tx: Option<&TuiEventSender>) {
        if key.code == KeyCode::Char('x') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_leader();
            return;
        }
        if key.code == KeyCode::Char('p') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_palette(self.palette.scope);
            return;
        }
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.request_quit();
            return;
        }
        if key.code == KeyCode::Char('h') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_help();
            return;
        }

        let Some(form) = self.command_form.as_mut() else {
            self.restore_default_mode();
            return;
        };
        if form.editing.is_some() {
            match key.code {
                KeyCode::Esc => form.editing = None,
                KeyCode::Enter => {
                    let field = form.selected_field();
                    let draft = form.editing.take().expect("active field editor").draft;
                    apply_command_form_edit(form, field, draft);
                }
                KeyCode::Left => form
                    .editing
                    .as_mut()
                    .expect("active field editor")
                    .move_left(),
                KeyCode::Right => form
                    .editing
                    .as_mut()
                    .expect("active field editor")
                    .move_right(),
                KeyCode::Home => form.editing.as_mut().expect("active field editor").cursor = 0,
                KeyCode::End => {
                    let editor = form.editing.as_mut().expect("active field editor");
                    editor.cursor = editor.draft.len();
                }
                KeyCode::Backspace => form
                    .editing
                    .as_mut()
                    .expect("active field editor")
                    .backspace(),
                KeyCode::Delete => form.editing.as_mut().expect("active field editor").delete(),
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    form.editing.as_mut().expect("active field editor").clear()
                }
                KeyCode::Char(character)
                    if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
                {
                    form.editing
                        .as_mut()
                        .expect("active field editor")
                        .insert(character);
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Esc => {
                self.command_form = None;
                self.restore_default_mode();
            }
            KeyCode::Up => form.selected = form.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Tab => {
                form.selected = (form.selected + 1) % form.field_count()
            }
            KeyCode::BackTab => {
                form.selected = (form.selected + form.field_count() - 1) % form.field_count()
            }
            KeyCode::Char(' ') | KeyCode::Enter => {
                if command_form_is_launch(form) {
                    self.launch_command_form(event_tx);
                } else {
                    update_command_form_field(form);
                }
            }
            _ => {}
        }
    }

    fn launch_command_form(&mut self, event_tx: Option<&TuiEventSender>) {
        let Some(form) = self.command_form.take() else {
            return;
        };
        let kind = form.kind;
        let values = form.values;
        let mut remembered = values.clone();
        remembered.yes = false;
        self.command_form_memory
            .insert(self.selected_target.context.short_label(), remembered);
        self.mode.replace(InteractionMode::Normal);
        self.start_command_with_values(kind, values, event_tx);
    }

    #[cfg(test)]
    fn start_command(&mut self, kind: CommandKind, event_tx: Option<&TuiEventSender>) {
        let mut values = CommandFormValues::default();
        values.yes = self.command_options.yes;
        values.post_deploy = if self.command_options.reset {
            PostDeployPolicy::Reset
        } else {
            PostDeployPolicy::None
        };
        self.start_command_with_values(kind, values, event_tx);
    }

    fn start_command_with_values(
        &mut self,
        kind: CommandKind,
        values: CommandFormValues,
        event_tx: Option<&TuiEventSender>,
    ) {
        self.command_options = values.command_options();
        if self.command_is_running() {
            self.append_local_command_line("command already running");
            return;
        }
        self.open_dev_workspace(DevView::BuildDeploy);
        let take_input = self.dev_panel_focused(DevView::BuildDeploy);
        self.archive_current_command();
        if self.dev_context_unavailable() {
            self.command_run = Some(CommandRun::new(
                self.next_command_id,
                kind,
                self.command_args(kind, &values),
                self.command_options,
                self.selected_target.context.short_label(),
            ));
            self.next_command_id += 1;
            self.append_local_command_line("selected context is ops-only");
            self.set_command_status(CommandStatus::Failed);
            return;
        }
        let args = self.command_args(kind, &values);
        let command_id = self.next_command_id;
        self.next_command_id += 1;
        self.mode.replace(if take_input {
            InteractionMode::TerminalInput
        } else {
            InteractionMode::Normal
        });
        self.command_run = Some(CommandRun::new(
            command_id,
            kind,
            args.clone(),
            self.command_options,
            self.selected_target.context.short_label(),
        ));
        if let Some((cols, rows)) = self.dev_pty_size(DevView::BuildDeploy)
            && let Some(run) = self.command_run.as_mut()
        {
            run.terminal.resize(rows, cols);
        }
        self.append_local_command_line(format!("$ {}", command_display(&args)));

        let Some(event_tx) = event_tx else {
            return;
        };

        let spec = match self.command_spec(args) {
            Ok(spec) => spec,
            Err(error) => {
                self.append_local_command_line(format!("failed to prepare command: {error:#}"));
                self.set_command_status(CommandStatus::Failed);
                self.mode.replace(InteractionMode::Normal);
                return;
            }
        };

        match spawn_nested_cli(
            spec,
            event_tx.control(),
            event_tx.output(),
            NestedCliTarget::Command,
        ) {
            Ok(mut runtime) => {
                if let Some((cols, rows)) = self.dev_pty_size(DevView::BuildDeploy) {
                    let _ = runtime.resize(cols, rows);
                }
                if let Some(run) = self.command_run.as_mut() {
                    run.runtime = Some(runtime);
                    let stop = Arc::new(AtomicBool::new(false));
                    spawn_command_spinner(command_id, event_tx.clone(), stop.clone());
                    run.spinner_stop = Some(stop);
                }
            }
            Err(error) => {
                self.append_local_command_line(format!("failed to start command: {error:#}"));
                self.set_command_status(CommandStatus::Failed);
                self.mode.replace(InteractionMode::Normal);
            }
        }
    }

    fn handle_spinner_tick(&mut self, command_id: u64) {
        if let Some(run) = self.command_run.as_mut()
            && run.id == command_id
            && matches!(
                run.status,
                CommandStatus::Running | CommandStatus::Cancelling
            )
        {
            run.spinner_frame = run.spinner_frame.wrapping_add(1);
        }
    }

    fn command_args(&self, kind: CommandKind, values: &CommandFormValues) -> Vec<String> {
        let mut args = match kind {
            CommandKind::Plan => vec!["deploy".to_string(), "--plan".to_string()],
            CommandKind::Build => vec!["build".to_string()],
            CommandKind::Deploy => vec!["deploy".to_string()],
            CommandKind::Clean => vec!["clean".to_string()],
        };
        if kind == CommandKind::Build {
            if values.skip_check {
                args.push("--skip-check".to_string());
            }
        }
        if matches!(
            kind,
            CommandKind::Build | CommandKind::Plan | CommandKind::Deploy
        ) && values.force_build
        {
            args.push("--force-build".to_string());
        }
        if matches!(kind, CommandKind::Plan | CommandKind::Deploy) {
            if values.full_diff {
                args.push("--full-diff".to_string());
            }
            if !values.rollback_version.trim().is_empty() {
                args.extend([
                    "--version".to_string(),
                    values.rollback_version.trim().to_string(),
                ]);
            } else if !values.rollback_revision.trim().is_empty() {
                args.extend([
                    "--revision".to_string(),
                    values.rollback_revision.trim().to_string(),
                ]);
            }
            match values.post_deploy {
                PostDeployPolicy::None => {}
                PostDeployPolicy::UpdateAuto => {
                    args.extend(["--update-agents".to_string(), "auto".to_string()])
                }
                PostDeployPolicy::UpdateManual => {
                    args.extend(["--update-agents".to_string(), "manual".to_string()])
                }
                PostDeployPolicy::Redeploy => args.push("--redeploy-agents".to_string()),
                PostDeployPolicy::Reset => args.push("--reset".to_string()),
            }
        }
        if values.yes {
            args.push("--yes".to_string());
        }
        args
    }

    fn command_spec(&self, args: Vec<String>) -> anyhow::Result<NestedCliSpec> {
        self.nested_cli_spec(args)
    }

    fn append_command_output(&mut self, bytes: &[u8]) {
        if let Some(run) = self.command_run.as_mut() {
            run.terminal.feed(bytes);
        }
    }

    fn append_local_command_line(&mut self, line: impl AsRef<str>) {
        if let Some(run) = self.command_run.as_mut() {
            run.terminal.feed_local_line(line);
        }
    }

    fn finish_command(&mut self, exit: CommandExit, event_tx: &TuiEventSender) {
        if let Some(run) = self.command_run.as_mut() {
            if run.status != CommandStatus::Killed {
                run.status = if exit.success {
                    CommandStatus::Succeeded
                } else {
                    CommandStatus::Failed
                };
            }
            run.exit_code = exit.code;
            run.finished_at = Some(Instant::now());
            run.runtime = None;
            run.stop_spinner();
            run.terminal.feed_local_line(match run.status {
                CommandStatus::Succeeded => "command succeeded".to_string(),
                CommandStatus::Failed => {
                    format!("command failed with exit code {}", exit.code.unwrap_or(1))
                }
                CommandStatus::Killed => "command killed".to_string(),
                CommandStatus::Running | CommandStatus::Cancelling => "command exited".to_string(),
            });
        }
        self.trim_completed_job_capacity();
        if (self.mode == InteractionMode::TerminalInput
            && self.dev_panel_focused(DevView::BuildDeploy))
            || (self.mode == InteractionMode::TerminalScrollback
                && self.dev_focus == DevView::BuildDeploy)
        {
            self.mode.reset(InteractionMode::Normal);
        }
        self.resume_pending_context_switch_if_ready(Some(event_tx));
    }

    fn cancel_or_force_kill_command(&mut self) {
        let Some(run) = self.command_run.as_mut() else {
            return;
        };

        match run.status {
            CommandStatus::Running => {
                if let Some(runtime) = run.runtime.as_mut() {
                    if let Err(error) = runtime.send_ctrl_c() {
                        run.terminal
                            .feed_local_line(format!("failed to send cancel: {error:#}"));
                    }
                }
                run.status = CommandStatus::Cancelling;
                run.stop_requested_at = Some(Instant::now());
                run.terminal.feed_local_line("cancel requested");
            }
            CommandStatus::Cancelling => {
                if !run.force_stop_available() {
                    let remaining = FORCE_STOP_DELAY
                        .saturating_sub(run.stop_requested_at.expect("cancelling job").elapsed())
                        .as_secs_f32();
                    run.terminal
                        .feed_local_line(format!("force stop is available in {remaining:.1}s"));
                    return;
                }
                if let Some(runtime) = run.runtime.as_mut()
                    && let Err(error) = runtime.kill()
                {
                    run.terminal
                        .feed_local_line(format!("failed to force kill: {error:#}"));
                }
                run.runtime = None;
                run.status = CommandStatus::Killed;
                run.finished_at = Some(Instant::now());
                run.stop_spinner();
                run.terminal.feed_local_line("force killed");
                self.mode.replace(InteractionMode::Normal);
            }
            CommandStatus::Succeeded | CommandStatus::Failed | CommandStatus::Killed => {}
        }
    }

    fn cleanup_running_command(&mut self) {
        if let Some(run) = self.command_run.as_mut()
            && let Some(runtime) = run.runtime.as_mut()
        {
            let _ = runtime.kill();
            run.stop_spinner();
        }
        self.cleanup_server();
        self.cleanup_repl();
        self.ops.agents.stop_refresh_spinner();
        if let Some(stop) = self.ops.agents.auto_refresh_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.ops.stream.disconnect();
    }

    fn save_preferences(&mut self) {
        if let Err(error) = write_tui_preferences(
            &self.preferences_path,
            &TuiPreferences::from_state(&self.layout, &self.ops.agents.table),
        ) {
            self.preferences_error = Some(format!("failed to save TUI preferences: {error:#}"));
        }
    }

    fn command_is_running(&self) -> bool {
        self.command_run.as_ref().is_some_and(|run| {
            matches!(
                run.status,
                CommandStatus::Running | CommandStatus::Cancelling
            )
        })
    }

    fn archive_current_command(&mut self) {
        let Some(run) = self.command_run.take() else {
            return;
        };
        debug_assert!(!matches!(
            run.status,
            CommandStatus::Running | CommandStatus::Cancelling
        ));
        self.completed_jobs.push_front(run);
        self.trim_completed_job_capacity();
    }

    fn trim_completed_job_capacity(&mut self) {
        let current_completed = usize::from(self.command_run.as_ref().is_some_and(|run| {
            !matches!(
                run.status,
                CommandStatus::Running | CommandStatus::Cancelling
            )
        }));
        let history_limit = COMPLETED_JOB_LIMIT.saturating_sub(current_completed);
        while self.completed_jobs.len() > history_limit {
            self.completed_jobs.pop_back();
        }
    }

    fn set_command_status(&mut self, status: CommandStatus) {
        if let Some(run) = self.command_run.as_mut() {
            run.status = status;
            run.runtime = None;
            if !matches!(status, CommandStatus::Running | CommandStatus::Cancelling) {
                run.stop_spinner();
            }
        }
    }

    fn resize_nested_sessions(&mut self, cols: u16, rows: u16) {
        let snapshot = layout::compute(LayoutInput {
            area: Rect::new(0, 0, cols, rows),
            active_workspace: self.active_workspace,
            dev_primary: self.dev_primary,
            focused_dev_view: self.dev_focus,
            mode: self.mode.current(),
            context_picker_rows: context_picker_layout_rows(&self.context_switcher),
            context_picker_selected: self.context_switcher.selected,
            context_picker_prefix_height: context_picker_prefix_height(&self.context_switcher),
            ops_details_visible: self.ops_details_requested(),
            ops_layout_id: self.ops_layout_id(),
            dev_session_status_widths: footer_session_status_widths(self, cols),
            layout: self.layout.clone(),
        });
        self.geometry.update(snapshot);
        self.sync_nested_session_sizes();
    }

    fn sync_nested_session_sizes(&mut self) {
        if let Some(area) = self
            .geometry
            .region(RegionKind::DevViewBody(DevView::BuildDeploy))
            && let Some(run) = self.command_run.as_mut()
        {
            let (cols, rows) = pty_size_for_region(area);
            if run.terminal.size() != (rows, cols) {
                run.terminal.resize(rows, cols);
                if let Some(runtime) = run.runtime.as_mut() {
                    let _ = runtime.resize(cols, rows);
                }
            }
        }
        if let Some(area) = self
            .geometry
            .region(RegionKind::DevViewBody(DevView::Server))
        {
            let (cols, rows) = pty_size_for_region(area);
            if self.server.run.terminal.size() != (rows, cols) {
                self.server.run.terminal.resize(rows, cols);
                if let Some(runtime) = self.server.run.runtime.as_mut() {
                    let _ = runtime.resize(cols, rows);
                }
            }
        }
        if let Some(area) = self.geometry.region(RegionKind::DevViewBody(DevView::Repl)) {
            let (cols, rows) = pty_size_for_region(area);
            if self.repl.run.screen.size() != (rows, cols) {
                self.repl.run.screen.resize(rows, cols);
                if let Some(runtime) = self.repl.run.runtime.as_mut() {
                    let _ = runtime.resize(cols, rows);
                }
            }
        }
    }

    fn scroll_output_up_by(&mut self, amount: usize) {
        if let Some(run) = self.command_run.as_mut() {
            run.terminal.scroll_up(amount);
        }
    }

    fn scroll_output_down_by(&mut self, amount: usize) {
        if let Some(run) = self.command_run.as_mut() {
            run.terminal.scroll_down(amount);
        }
    }

    fn scroll_output_top(&mut self) {
        if let Some(run) = self.command_run.as_mut() {
            run.terminal.scroll_top();
        }
    }

    fn scroll_output_bottom(&mut self) {
        if let Some(run) = self.command_run.as_mut() {
            run.terminal.scroll_bottom();
        }
    }

    fn open_server_form(&mut self, restart: bool, clean: bool) {
        let key = self.selected_target.context.short_label();
        let mut values = self
            .server_form_memory
            .get(&key)
            .cloned()
            .unwrap_or_else(|| ServerFormValues::new(&self.selected_target.context.config_dir));
        values.clean |= clean;
        values.yes = false;
        self.session_form = Some(SessionReviewForm::Server {
            values,
            selected: 0,
            editing: None,
            restart,
            error: None,
        });
        self.mode.replace(InteractionMode::SessionForm);
    }

    fn open_repl_form(&mut self, restart: bool) {
        let key = self.selected_target.context.short_label();
        let mut values = self.repl_form_memory.get(&key).cloned().unwrap_or_default();
        values.yes = false;
        self.session_form = Some(SessionReviewForm::Repl {
            values,
            selected: 0,
            editing: None,
            restart,
        });
        self.mode.replace(InteractionMode::SessionForm);
    }

    fn handle_session_form_key(&mut self, key: KeyEvent, event_tx: Option<&TuiEventSender>) {
        if key.code == KeyCode::Char('x') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_leader();
            return;
        }
        if key.code == KeyCode::Char('p') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_palette(self.palette.scope);
            return;
        }
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.request_quit();
            return;
        }
        if key.code == KeyCode::Char('h') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_help();
            return;
        }
        let Some(form) = self.session_form.as_mut() else {
            self.restore_default_mode();
            return;
        };

        if form.editing().is_some() {
            match key.code {
                KeyCode::Esc => {
                    form.take_editing();
                }
                KeyCode::Enter => {
                    let field = form.selected_field();
                    let draft = form.take_editing().expect("active field editor").draft;
                    apply_session_form_edit(form, field, draft);
                }
                KeyCode::Left => form.editing_mut().expect("active field editor").move_left(),
                KeyCode::Right => form
                    .editing_mut()
                    .expect("active field editor")
                    .move_right(),
                KeyCode::Home => form.editing_mut().expect("active field editor").cursor = 0,
                KeyCode::End => {
                    let editor = form.editing_mut().expect("active field editor");
                    editor.cursor = editor.draft.len();
                }
                KeyCode::Backspace => form.editing_mut().expect("active field editor").backspace(),
                KeyCode::Delete => form.editing_mut().expect("active field editor").delete(),
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    form.editing_mut().expect("active field editor").clear()
                }
                KeyCode::Char(character)
                    if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
                {
                    form.editing_mut()
                        .expect("active field editor")
                        .insert(character);
                }
                _ => {}
            }
            form.clear_error();
            return;
        }

        let count = form.field_count();
        match key.code {
            KeyCode::Esc => {
                self.session_form = None;
                self.restore_default_mode();
            }
            KeyCode::Up => form.set_selected(form.selected().saturating_sub(1)),
            KeyCode::Down | KeyCode::Tab => form.set_selected((form.selected() + 1) % count),
            KeyCode::BackTab => form.set_selected((form.selected() + count - 1) % count),
            KeyCode::Char(' ') | KeyCode::Enter => {
                if form.selected() == 0 {
                    self.launch_session_form(event_tx);
                } else {
                    update_session_form_field(form);
                }
            }
            _ => {}
        }
    }

    fn launch_session_form(&mut self, event_tx: Option<&TuiEventSender>) {
        let Some(mut form) = self.session_form.take() else {
            return;
        };
        match &mut form {
            SessionReviewForm::Server {
                values,
                restart,
                error,
                ..
            } => {
                if let Err(message) = validate_server_form(values) {
                    *error = Some(message);
                    self.session_form = Some(form);
                    return;
                }
                let values = values.clone();
                let mut remembered = values.clone();
                remembered.yes = false;
                self.server_form_memory
                    .insert(self.selected_target.context.short_label(), remembered);
                self.mode.replace(InteractionMode::Normal);
                if *restart && self.server.run.is_running() {
                    self.open_dev_workspace(DevView::Server);
                    self.pending_server_restart = Some(values);
                    self.stop_server();
                } else {
                    self.start_server_with_values(values, event_tx);
                }
            }
            SessionReviewForm::Repl {
                values, restart, ..
            } => {
                let values = values.clone();
                let mut remembered = values.clone();
                remembered.yes = false;
                self.repl_form_memory
                    .insert(self.selected_target.context.short_label(), remembered);
                self.mode.replace(InteractionMode::Normal);
                if *restart && self.repl.is_running() {
                    self.open_dev_workspace(DevView::Repl);
                    self.pending_repl_restart = Some(values);
                    self.stop_repl();
                } else {
                    self.start_repl_with_values(values, event_tx);
                }
            }
        }
    }

    fn start_server_with_values(
        &mut self,
        values: ServerFormValues,
        event_tx: Option<&TuiEventSender>,
    ) {
        self.open_dev_workspace(DevView::Server);
        self.mode.replace(InteractionMode::Normal);
        if self.local_server_unavailable() {
            self.server
                .run
                .terminal
                .feed_local_line("local server is unavailable");
            return;
        }
        if self.server.run.is_running() {
            self.server
                .run
                .terminal
                .feed_local_line("server already running");
            return;
        }

        let clean = values.clean;
        let args = server_args_from_values(&values);
        let ports_file =
            (!values.ports_file.trim().is_empty()).then(|| PathBuf::from(values.ports_file.trim()));
        let ports_file_before_modified = ports_file
            .as_ref()
            .and_then(|path| std::fs::metadata(path).ok())
            .and_then(|metadata| metadata.modified().ok());
        self.mode.replace(InteractionMode::Normal);
        self.server.run = ServerRun::new(
            self.server.next_id,
            clean,
            args.clone(),
            self.server.launch_label.clone(),
            self.selected_target.server_identity.clone(),
            ports_file,
            ports_file_before_modified,
        );
        if let Some((cols, rows)) = self.dev_pty_size(DevView::Server) {
            self.server.run.terminal.resize(rows, cols);
        }
        self.server.next_id += 1;
        self.server
            .run
            .terminal
            .feed_local_line(format!("$ {}", command_display(&args)));

        let Some(event_tx) = event_tx else {
            return;
        };

        let spec = match self.server_spec(args) {
            Ok(spec) => spec,
            Err(error) => {
                self.server
                    .run
                    .terminal
                    .feed_local_line(format!("failed to prepare server: {error:#}"));
                self.server.run.status = ServerStatus::Failed;
                self.mode.replace(InteractionMode::Normal);
                return;
            }
        };

        match spawn_nested_cli(
            spec,
            event_tx.control(),
            event_tx.output(),
            NestedCliTarget::Server,
        ) {
            Ok(mut runtime) => {
                if let Some((cols, rows)) = self.dev_pty_size(DevView::Server) {
                    let _ = runtime.resize(cols, rows);
                }
                self.server.run.runtime = Some(runtime);
                self.server.run.mark_spawned();
                let stop = Arc::new(AtomicBool::new(false));
                spawn_server_spinner(self.server.run.id, event_tx.clone(), stop.clone());
                self.server.run.spinner_stop = Some(stop);
            }
            Err(error) => {
                self.server
                    .run
                    .terminal
                    .feed_local_line(format!("failed to start server: {error:#}"));
                self.server.run.status = ServerStatus::Failed;
                self.mode.replace(InteractionMode::Normal);
            }
        }
    }

    fn server_spec(&self, args: Vec<String>) -> anyhow::Result<NestedCliSpec> {
        self.nested_cli_spec_with_context_args(args, &self.server.cli_args)
    }

    fn stop_server(&mut self) {
        match self.server.run.status {
            ServerStatus::Starting | ServerStatus::Running => {
                if let Some(runtime) = self.server.run.runtime.as_mut() {
                    if let Err(error) = runtime.send_ctrl_c() {
                        self.server
                            .run
                            .terminal
                            .feed_local_line(format!("failed to stop server: {error:#}"));
                    }
                }
                self.server.run.status = ServerStatus::Stopping;
                self.server.run.stop_requested_at = Some(Instant::now());
                self.server
                    .run
                    .terminal
                    .feed_local_line("server stop requested");
            }
            ServerStatus::Stopping => {
                if !self
                    .server
                    .run
                    .stop_requested_at
                    .is_some_and(|requested| requested.elapsed() >= FORCE_STOP_DELAY)
                {
                    self.server.run.terminal.feed_local_line(
                        "force stop becomes available five seconds after the first stop",
                    );
                    return;
                }
                if let Some(runtime) = self.server.run.runtime.as_mut()
                    && let Err(error) = runtime.kill()
                {
                    self.server
                        .run
                        .terminal
                        .feed_local_line(format!("failed to force kill server: {error:#}"));
                }
                self.server.run.runtime = None;
                self.server.run.status = ServerStatus::Stopped;
                self.server.run.stop_requested_at = None;
                self.server.run.stop_spinner();
                self.server
                    .run
                    .terminal
                    .feed_local_line("server force killed");
            }
            ServerStatus::Stopped | ServerStatus::Failed => {}
        }
    }

    fn finish_server(&mut self, exit: CommandExit, event_tx: &TuiEventSender) {
        let pending_restart = self.pending_server_restart.take();
        self.server.run.runtime = None;
        self.server.run.stop_spinner();
        self.server.run.exit_code = exit.code;
        self.server.run.status = if pending_restart.is_some() {
            ServerStatus::Stopped
        } else if exit.success || matches!(self.server.run.status, ServerStatus::Stopping) {
            ServerStatus::Stopped
        } else {
            ServerStatus::Failed
        };
        self.server
            .run
            .terminal
            .feed_local_line(match self.server.run.status {
                ServerStatus::Stopped => "server stopped".to_string(),
                ServerStatus::Failed => {
                    format!("server exited with code {}", exit.code.unwrap_or(1))
                }
                ServerStatus::Starting | ServerStatus::Running | ServerStatus::Stopping => {
                    "server exited".to_string()
                }
            });

        if (self.mode == InteractionMode::TerminalInput && self.dev_panel_focused(DevView::Server))
            || (self.mode == InteractionMode::TerminalScrollback
                && self.dev_focus == DevView::Server)
        {
            self.mode.reset(InteractionMode::Normal);
        }

        if let Some(values) = pending_restart {
            self.start_server_with_values(values, Some(event_tx));
        }
        self.resume_pending_context_switch_if_ready(Some(event_tx));
    }

    fn handle_server_spinner_tick(&mut self, server_id: u64) {
        if self.server.run.id == server_id && self.server.run.is_running() {
            self.server.run.spinner_frame = self.server.run.spinner_frame.wrapping_add(1);
            if self.server.run.bound_ports.is_none()
                && let Some(ports) = fresh_bound_server_ports(&self.server.run)
            {
                self.server.run.bound_ports = Some(ports);
            }
        }
    }

    fn cleanup_server(&mut self) {
        if let Some(runtime) = self.server.run.runtime.as_mut() {
            let _ = runtime.kill();
            self.server.run.stop_spinner();
        }
    }

    fn scroll_server_up_by(&mut self, amount: usize) {
        self.server.run.terminal.scroll_up(amount);
    }

    fn scroll_server_down_by(&mut self, amount: usize) {
        self.server.run.terminal.scroll_down(amount);
    }

    fn start_repl_with_values(
        &mut self,
        values: ReplFormValues,
        event_tx: Option<&TuiEventSender>,
    ) {
        self.open_dev_workspace(DevView::Repl);
        let take_input = self.dev_panel_focused(DevView::Repl);
        if self.dev_context_unavailable() {
            self.repl.run.last_error = Some("selected context is ops-only".to_string());
            self.mode.replace(InteractionMode::Normal);
            return;
        }
        let args = repl_args_from_values(&values);
        let (screen_cols, screen_rows) = self.dev_pty_size(DevView::Repl).unwrap_or_else(|| {
            let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
            let (rows, cols) = repl_screen_size_for_terminal(cols, rows);
            (cols, rows)
        });
        self.repl.run = ReplRun::new(
            args.clone(),
            screen_rows,
            screen_cols,
            self.selected_target.context.short_label(),
        );
        self.mode.replace(if take_input {
            InteractionMode::TerminalInput
        } else {
            InteractionMode::Normal
        });
        self.repl
            .run
            .screen
            .feed(format!("$ {}\r\n", command_display(&args)).as_bytes());

        let Some(event_tx) = event_tx else {
            return;
        };

        let spec = match self.repl_spec(args) {
            Ok(spec) => spec,
            Err(error) => {
                self.repl.run.status = ReplStatus::Failed;
                self.repl.run.last_error = Some(format!("failed to prepare REPL: {error:#}"));
                self.mode.replace(InteractionMode::Normal);
                return;
            }
        };

        match spawn_nested_cli(
            spec,
            event_tx.control(),
            event_tx.output(),
            NestedCliTarget::Repl,
        ) {
            Ok(mut runtime) => {
                let _ = runtime.resize(screen_cols, screen_rows);
                self.repl.run.status = ReplStatus::Running;
                self.repl.run.runtime = Some(runtime);
            }
            Err(error) => {
                self.repl.run.status = ReplStatus::Failed;
                self.repl.run.last_error = Some(format!("failed to start REPL: {error:#}"));
                self.mode.replace(InteractionMode::Normal);
            }
        }
    }

    fn repl_spec(&self, args: Vec<String>) -> anyhow::Result<NestedCliSpec> {
        self.nested_cli_spec(args)
    }

    fn nested_cli_spec(&self, args: Vec<String>) -> anyhow::Result<NestedCliSpec> {
        self.nested_cli_spec_with_context_args(args, &self.selected_target.cli_args)
    }

    fn nested_cli_spec_with_context_args(
        &self,
        args: Vec<String>,
        context_args: &[String],
    ) -> anyhow::Result<NestedCliSpec> {
        let mut env = HashMap::new();
        env.insert("CLICOLOR_FORCE".to_string(), "1".to_string());
        env.insert("FORCE_COLOR".to_string(), "1".to_string());
        if std::env::var("TERM").is_err() || std::env::var("TERM").is_ok_and(|term| term == "dumb")
        {
            env.insert("TERM".to_string(), "xterm-256color".to_string());
        }

        let mut full_args = context_args.to_vec();
        full_args.extend(args);

        Ok(NestedCliSpec {
            program: PathBuf::from(crate::binary_path_to_string()?),
            args: full_args,
            cwd: crate::fs::current_dir_lexical()?,
            env,
        })
    }

    fn handle_terminal_scrollback_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Char('x') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_leader();
            return;
        }
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.request_quit();
            return;
        }
        match key.code {
            KeyCode::Esc => {
                self.scroll_terminal_bottom();
                self.close_transient_mode();
            }
            KeyCode::Up => self.scroll_terminal_up(1),
            KeyCode::Down => self.scroll_terminal_down(1),
            KeyCode::PageUp => self.scroll_terminal_up(10),
            KeyCode::PageDown => self.scroll_terminal_down(10),
            KeyCode::Home => self.scroll_terminal_top(),
            KeyCode::End => self.scroll_terminal_bottom(),
            _ => {}
        }
    }

    fn scroll_terminal_up(&mut self, amount: usize) {
        match self.dev_focus {
            DevView::BuildDeploy => self.scroll_output_up_by(amount),
            DevView::Server => self.scroll_server_up_by(amount),
            DevView::Repl => self.repl.run.screen.scroll_up(amount),
        }
    }

    fn scroll_terminal_down(&mut self, amount: usize) {
        match self.dev_focus {
            DevView::BuildDeploy => self.scroll_output_down_by(amount),
            DevView::Server => self.scroll_server_down_by(amount),
            DevView::Repl => self.repl.run.screen.scroll_down(amount),
        }
    }

    fn scroll_terminal_top(&mut self) {
        match self.dev_focus {
            DevView::BuildDeploy => self.scroll_output_top(),
            DevView::Server => self.server.run.terminal.scroll_top(),
            DevView::Repl => self.repl.run.screen.scroll_top(),
        }
    }

    fn scroll_terminal_bottom(&mut self) {
        match self.dev_focus {
            DevView::BuildDeploy => self.scroll_output_bottom(),
            DevView::Server => self.server.run.terminal.scroll_bottom(),
            DevView::Repl => self.repl.run.screen.scroll_bottom(),
        }
    }

    fn append_repl_output(&mut self, bytes: &[u8]) {
        self.repl.run.screen.feed(bytes);
        if self.repl.run.status == ReplStatus::Starting {
            self.repl.run.status = ReplStatus::Running;
        }
    }

    fn handle_repl_output_closed(&mut self, error: Option<String>) {
        if let Some(error) = error {
            self.repl.run.last_error = Some(format!("REPL output closed: {error}"));
        }
    }

    fn finish_repl(&mut self, exit: CommandExit, event_tx: &TuiEventSender) {
        self.repl.run.runtime = None;
        self.repl.run.exit_code = exit.code;
        self.repl.run.status = if exit.success || self.repl.run.status == ReplStatus::Stopping {
            ReplStatus::Stopped
        } else {
            ReplStatus::Failed
        };
        self.repl.run.screen.feed(
            format!(
                "\r\nREPL {}\r\n",
                if self.repl.run.status == ReplStatus::Stopped {
                    "stopped"
                } else {
                    "failed"
                }
            )
            .as_bytes(),
        );
        let pending_restart = self.pending_repl_restart.take();
        if (self.mode == InteractionMode::TerminalInput && self.dev_panel_focused(DevView::Repl))
            || (self.mode == InteractionMode::TerminalScrollback && self.dev_focus == DevView::Repl)
        {
            self.mode.reset(InteractionMode::Normal);
        }
        if let Some(values) = pending_restart {
            self.start_repl_with_values(values, Some(event_tx));
        }
        self.resume_pending_context_switch_if_ready(Some(event_tx));
    }

    fn stop_repl(&mut self) {
        match self.repl.run.status {
            ReplStatus::Starting | ReplStatus::Running => {
                if let Some(runtime) = self.repl.run.runtime.as_mut()
                    && let Err(error) = runtime.send_ctrl_c()
                {
                    self.repl.run.last_error = Some(format!("failed to stop REPL: {error:#}"));
                }
                self.repl.run.status = ReplStatus::Stopping;
                self.repl.run.stop_requested_at = Some(Instant::now());
            }
            ReplStatus::Stopping => {
                if !self
                    .repl
                    .run
                    .stop_requested_at
                    .is_some_and(|requested| requested.elapsed() >= FORCE_STOP_DELAY)
                {
                    self.repl.run.last_error = Some(
                        "force stop becomes available five seconds after the first stop"
                            .to_string(),
                    );
                    return;
                }
                if let Some(runtime) = self.repl.run.runtime.as_mut()
                    && let Err(error) = runtime.kill()
                {
                    self.repl.run.last_error =
                        Some(format!("failed to force kill REPL: {error:#}"));
                }
                self.repl.run.runtime = None;
                self.repl.run.status = ReplStatus::Stopped;
                self.repl.run.stop_requested_at = None;
            }
            ReplStatus::Stopped | ReplStatus::Failed => {}
        }
    }

    fn cleanup_repl(&mut self) {
        if let Some(runtime) = self.repl.run.runtime.as_mut() {
            let _ = runtime.kill();
        }
    }

    fn dev_pty_size(&self, view: DevView) -> Option<(u16, u16)> {
        self.geometry
            .region(RegionKind::DevViewBody(view))
            .map(pty_size_for_region)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum LeaderGroup {
    #[default]
    Workspaces,
    Views,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum QuitChoice {
    #[default]
    Return,
    ForceQuit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AgentAction {
    Details,
    Oplog,
    Metrics,
    Stream,
    Ssh,
}

impl AgentAction {
    const ALL: [Self; 5] = [
        Self::Details,
        Self::Oplog,
        Self::Metrics,
        Self::Stream,
        Self::Ssh,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::Details => "Details",
            Self::Oplog => "Oplog",
            Self::Metrics => "Metrics",
            Self::Stream => "Stream",
            Self::Ssh => "SSH",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct AgentActionsState {
    identity: AgentIdentity,
    selected: usize,
}

impl QuitChoice {
    fn next(self) -> Self {
        match self {
            Self::Return => Self::ForceQuit,
            Self::ForceQuit => Self::Return,
        }
    }

    fn previous(self) -> Self {
        self.next()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LeaderState {
    group: Option<LeaderGroup>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandKind {
    Plan,
    Build,
    Deploy,
    Clean,
}

impl CommandKind {
    fn title(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Build => "build",
            Self::Deploy => "deploy",
            Self::Clean => "clean",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandStatus {
    Running,
    Cancelling,
    Succeeded,
    Failed,
    Killed,
}

impl CommandStatus {
    fn title(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Cancelling => "cancelling",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Killed => "killed",
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct CommandOptions {
    yes: bool,
    reset: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum PostDeployPolicy {
    #[default]
    None,
    UpdateAuto,
    UpdateManual,
    Redeploy,
    Reset,
}

impl PostDeployPolicy {
    fn next(self) -> Self {
        match self {
            Self::None => Self::UpdateAuto,
            Self::UpdateAuto => Self::UpdateManual,
            Self::UpdateManual => Self::Redeploy,
            Self::Redeploy => Self::Reset,
            Self::Reset => Self::None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::UpdateAuto => "update auto",
            Self::UpdateManual => "update manual",
            Self::Redeploy => "redeploy (state loss)",
            Self::Reset => "reset environment (destructive)",
        }
    }
}

#[derive(Debug, Clone, Default)]
struct CommandFormValues {
    skip_check: bool,
    force_build: bool,
    full_diff: bool,
    rollback_version: String,
    rollback_revision: String,
    post_deploy: PostDeployPolicy,
    yes: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviewField {
    Run,
    Yes,
    Clean,
    SkipCheck,
    ForceBuild,
    FullDiff,
    RollbackVersion,
    RollbackRevision,
    PostDeploy,
    SystemMemory,
    RouterAddress,
    RouterPort,
    CustomRequestPort,
    McpPort,
    PortsFile,
    DataDirectory,
    AgentFilesystemRoot,
    Language,
    StreamLogs,
    AutomaticImports,
}

const BUILD_REVIEW_FIELDS: &[ReviewField] = &[
    ReviewField::Run,
    ReviewField::Yes,
    ReviewField::SkipCheck,
    ReviewField::ForceBuild,
];
const DEPLOY_REVIEW_FIELDS: &[ReviewField] = &[
    ReviewField::Run,
    ReviewField::Yes,
    ReviewField::FullDiff,
    ReviewField::ForceBuild,
    ReviewField::RollbackVersion,
    ReviewField::RollbackRevision,
    ReviewField::PostDeploy,
];
const CLEAN_REVIEW_FIELDS: &[ReviewField] = &[ReviewField::Run, ReviewField::Yes];
const SERVER_REVIEW_FIELDS: &[ReviewField] = &[
    ReviewField::Run,
    ReviewField::Clean,
    ReviewField::Yes,
    ReviewField::SystemMemory,
    ReviewField::RouterAddress,
    ReviewField::RouterPort,
    ReviewField::CustomRequestPort,
    ReviewField::McpPort,
    ReviewField::PortsFile,
    ReviewField::DataDirectory,
    ReviewField::AgentFilesystemRoot,
];
const REPL_REVIEW_FIELDS: &[ReviewField] = &[
    ReviewField::Run,
    ReviewField::Yes,
    ReviewField::Language,
    ReviewField::StreamLogs,
    ReviewField::AutomaticImports,
    ReviewField::PostDeploy,
];

#[derive(Debug, Clone)]
struct TextEditState {
    draft: String,
    cursor: usize,
}

impl TextEditState {
    fn new(value: &str) -> Self {
        Self {
            draft: value.to_string(),
            cursor: value.len(),
        }
    }

    fn insert(&mut self, character: char) {
        self.draft.insert(self.cursor, character);
        self.cursor += character.len_utf8();
    }

    fn move_left(&mut self) {
        self.cursor = previous_char_boundary(&self.draft, self.cursor);
    }

    fn move_right(&mut self) {
        self.cursor = next_char_boundary(&self.draft, self.cursor);
    }

    fn backspace(&mut self) {
        let previous = previous_char_boundary(&self.draft, self.cursor);
        if previous < self.cursor {
            self.draft.drain(previous..self.cursor);
            self.cursor = previous;
        }
    }

    fn delete(&mut self) {
        let next = next_char_boundary(&self.draft, self.cursor);
        if self.cursor < next {
            self.draft.drain(self.cursor..next);
        }
    }

    fn clear(&mut self) {
        self.draft.clear();
        self.cursor = 0;
    }

    fn viewport(&self, width: usize) -> (String, usize) {
        if width == 0 {
            return (String::new(), 0);
        }
        let maximum_cursor_column = width.saturating_sub(1);
        let mut start = 0;
        while UnicodeWidthStr::width(&self.draft[start..self.cursor]) > maximum_cursor_column {
            start = next_char_boundary(&self.draft, start);
        }
        let cursor_column = UnicodeWidthStr::width(&self.draft[start..self.cursor]);
        let mut end = start;
        let mut used = 0_usize;
        for (offset, character) in self.draft[start..].char_indices() {
            let character_width = character.width().unwrap_or_default();
            if used.saturating_add(character_width) > width {
                break;
            }
            used = used.saturating_add(character_width);
            end = start + offset + character.len_utf8();
        }
        (self.draft[start..end].to_string(), cursor_column)
    }
}

fn previous_char_boundary(value: &str, cursor: usize) -> usize {
    value[..cursor]
        .char_indices()
        .next_back()
        .map(|(index, _)| index)
        .unwrap_or_default()
}

fn next_char_boundary(value: &str, cursor: usize) -> usize {
    value[cursor..]
        .chars()
        .next()
        .map(|character| cursor + character.len_utf8())
        .unwrap_or(cursor)
}

fn previous_word_boundary(value: &str, cursor: usize) -> usize {
    let mut index = cursor.min(value.len());
    while index > 0 {
        let previous = previous_char_boundary(value, index);
        if !value[previous..index].chars().all(char::is_whitespace) {
            break;
        }
        index = previous;
    }
    while index > 0 {
        let previous = previous_char_boundary(value, index);
        if value[previous..index].chars().all(char::is_whitespace) {
            break;
        }
        index = previous;
    }
    index
}

fn next_word_boundary(value: &str, cursor: usize) -> usize {
    let mut index = cursor.min(value.len());
    while index < value.len() {
        let next = next_char_boundary(value, index);
        if value[index..next].chars().all(char::is_whitespace) {
            break;
        }
        index = next;
    }
    while index < value.len() {
        let next = next_char_boundary(value, index);
        if !value[index..next].chars().all(char::is_whitespace) {
            break;
        }
        index = next;
    }
    index
}

fn current_line_start(value: &str, cursor: usize) -> usize {
    value[..cursor.min(value.len())]
        .rfind('\n')
        .map_or(0, |line_break| line_break + 1)
}

fn current_line_end(value: &str, cursor: usize) -> usize {
    value[cursor.min(value.len())..]
        .find('\n')
        .map_or(value.len(), |line_break| cursor + line_break)
}

impl CommandFormValues {
    fn command_options(&self) -> CommandOptions {
        CommandOptions {
            yes: self.yes,
            reset: self.post_deploy == PostDeployPolicy::Reset,
        }
    }
}

#[derive(Debug, Clone)]
struct CommandReviewForm {
    kind: CommandKind,
    values: CommandFormValues,
    selected: usize,
    editing: Option<TextEditState>,
}

impl CommandReviewForm {
    fn new(kind: CommandKind, mut values: CommandFormValues) -> Self {
        values.yes = false;
        Self {
            kind,
            values,
            selected: 0,
            editing: None,
        }
    }

    fn field_count(&self) -> usize {
        self.fields().len()
    }

    fn fields(&self) -> &'static [ReviewField] {
        match self.kind {
            CommandKind::Build => BUILD_REVIEW_FIELDS,
            CommandKind::Plan | CommandKind::Deploy => DEPLOY_REVIEW_FIELDS,
            CommandKind::Clean => CLEAN_REVIEW_FIELDS,
        }
    }

    fn selected_field(&self) -> ReviewField {
        self.fields()[self.selected]
    }
}

fn command_form_is_launch(form: &CommandReviewForm) -> bool {
    form.selected_field() == ReviewField::Run
}

fn update_command_form_field(form: &mut CommandReviewForm) {
    match form.selected_field() {
        ReviewField::Yes => form.values.yes = !form.values.yes,
        ReviewField::SkipCheck => form.values.skip_check = !form.values.skip_check,
        ReviewField::ForceBuild => form.values.force_build = !form.values.force_build,
        ReviewField::FullDiff => form.values.full_diff = !form.values.full_diff,
        ReviewField::RollbackVersion => {
            form.editing = Some(TextEditState::new(&form.values.rollback_version));
        }
        ReviewField::RollbackRevision => {
            form.editing = Some(TextEditState::new(&form.values.rollback_revision));
        }
        ReviewField::PostDeploy => form.values.post_deploy = form.values.post_deploy.next(),
        _ => {}
    }
}

fn apply_command_form_edit(form: &mut CommandReviewForm, field: ReviewField, value: String) {
    match field {
        ReviewField::RollbackVersion => {
            form.values.rollback_version = value;
            if !form.values.rollback_version.is_empty() {
                form.values.rollback_revision.clear();
            }
        }
        ReviewField::RollbackRevision => {
            form.values.rollback_revision = value;
            if !form.values.rollback_revision.is_empty() {
                form.values.rollback_version.clear();
            }
        }
        _ => {}
    }
}

struct CommandRun {
    id: u64,
    kind: CommandKind,
    status: CommandStatus,
    options: CommandOptions,
    args: Vec<String>,
    launch_context: String,
    terminal: TerminalScreen,
    runtime: Option<NestedCliRuntime>,
    spinner_frame: usize,
    spinner_stop: Option<Arc<AtomicBool>>,
    exit_code: Option<i32>,
    started_at: Instant,
    finished_at: Option<Instant>,
    stop_requested_at: Option<Instant>,
}

impl CommandRun {
    fn new(
        id: u64,
        kind: CommandKind,
        args: Vec<String>,
        options: CommandOptions,
        launch_context: String,
    ) -> Self {
        Self {
            id,
            kind,
            status: CommandStatus::Running,
            options,
            args,
            launch_context,
            terminal: TerminalScreen::new(20, 80),
            runtime: None,
            spinner_frame: 0,
            spinner_stop: None,
            exit_code: None,
            started_at: Instant::now(),
            finished_at: None,
            stop_requested_at: None,
        }
    }

    fn stop_spinner(&mut self) {
        if let Some(stop) = self.spinner_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }

    fn elapsed(&self) -> Duration {
        self.finished_at
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(self.started_at)
    }

    fn force_stop_available(&self) -> bool {
        self.stop_requested_at
            .is_some_and(|requested| requested.elapsed() >= FORCE_STOP_DELAY)
    }
}

struct LocalServerService {
    available: bool,
    cli_args: Vec<String>,
    launch_label: String,
    next_id: u64,
    run: ServerRun,
}

struct ReplState {
    run: ReplRun,
}

const DEPLOYMENT_COLUMNS: [PaneTableColumn<'static>; 3] = [
    PaneTableColumn {
        id: "revision",
        title: "Revision",
        minimum_width: 8,
        width: 10,
        alignment: Alignment::Right,
        required: true,
        default_visible: true,
        policy: CellPolicy::Ellipsis,
    },
    PaneTableColumn {
        id: "version",
        title: "Version",
        minimum_width: 12,
        width: 28,
        alignment: Alignment::Left,
        required: true,
        default_visible: true,
        policy: CellPolicy::Ellipsis,
    },
    PaneTableColumn {
        id: "hash",
        title: "Deployment hash",
        minimum_width: 16,
        width: 44,
        alignment: Alignment::Left,
        required: true,
        default_visible: true,
        policy: CellPolicy::Ellipsis,
    },
];

const DEPLOYMENT_CHANGE_COLUMNS: [PaneTableColumn<'static>; 5] = [
    PaneTableColumn {
        id: "change",
        title: "Change",
        minimum_width: 8,
        width: 10,
        alignment: Alignment::Left,
        required: true,
        default_visible: true,
        policy: CellPolicy::Ellipsis,
    },
    PaneTableColumn {
        id: "kind",
        title: "Kind",
        minimum_width: 12,
        width: 26,
        alignment: Alignment::Left,
        required: true,
        default_visible: true,
        policy: CellPolicy::Ellipsis,
    },
    PaneTableColumn {
        id: "name",
        title: "Name",
        minimum_width: 14,
        width: 30,
        alignment: Alignment::Left,
        required: true,
        default_visible: true,
        policy: CellPolicy::Ellipsis,
    },
    PaneTableColumn {
        id: "before",
        title: "Before",
        minimum_width: 12,
        width: 34,
        alignment: Alignment::Left,
        required: true,
        default_visible: true,
        policy: CellPolicy::Ellipsis,
    },
    PaneTableColumn {
        id: "after",
        title: "After",
        minimum_width: 12,
        width: 34,
        alignment: Alignment::Left,
        required: true,
        default_visible: true,
        policy: CellPolicy::Ellipsis,
    },
];

fn agent_id_highlight_tone(kind: AgentIdHighlightKind) -> Option<CellTone> {
    match kind {
        AgentIdHighlightKind::Str => Some(CellTone::Success),
        AgentIdHighlightKind::Num => Some(CellTone::Info),
        AgentIdHighlightKind::Lit => Some(CellTone::Warning),
        AgentIdHighlightKind::Open
        | AgentIdHighlightKind::Close
        | AgentIdHighlightKind::Comma
        | AgentIdHighlightKind::Punct => Some(CellTone::Muted),
        AgentIdHighlightKind::Ident => None,
    }
}

fn agent_id_table_cell(agent_id: &str) -> PaneTableCell {
    PaneTableCell {
        spans: highlight_agent_id(agent_id)
            .into_iter()
            .map(|span| PaneTableCellSpan {
                text: span.text.to_string(),
                tone: span.kind.and_then(agent_id_highlight_tone),
            })
            .collect(),
    }
}

fn agent_id_line_spans(agent_id: &str) -> Vec<Span<'static>> {
    highlight_agent_id(agent_id)
        .into_iter()
        .map(|span| {
            let color = span
                .kind
                .and_then(agent_id_highlight_tone)
                .map_or(theme().text, |tone| tone.color(&theme()));
            Span::styled(span.text.to_string(), Style::default().fg(color))
        })
        .collect()
}

fn ops_environment_snapshot(
    environment: crate::model::environment::ResolvedEnvironmentIdentity,
) -> OpsEnvironmentSnapshot {
    let server_environment = environment.server_environment;
    let deployment =
        server_environment
            .current_deployment
            .map(|deployment| OpsDeploymentSnapshot {
                deployment_revision: deployment.deployment_revision.to_string(),
                version: deployment.deployment_version.0,
                hash: deployment.deployment_hash.to_string(),
            });
    OpsEnvironmentSnapshot { deployment }
}

impl LocalServerService {
    fn from_launch(launch: &TuiLaunchConfig) -> Self {
        Self {
            cli_args: local_server_args_from_launch_flags(&launch.base_flags),
            launch_label: "local server".to_string(),
            ..Self::default()
        }
    }
}

impl Default for LocalServerService {
    fn default() -> Self {
        Self {
            available: true,
            cli_args: Vec::new(),
            launch_label: "local server".to_string(),
            next_id: 1,
            run: ServerRun::default(),
        }
    }
}

impl Default for ReplState {
    fn default() -> Self {
        Self {
            run: ReplRun::default(),
        }
    }
}

struct ServerRun {
    id: u64,
    status: ServerStatus,
    clean: bool,
    args: Vec<String>,
    launch_context: String,
    server_identity: Option<ServerIdentity>,
    terminal: TerminalScreen,
    runtime: Option<NestedCliRuntime>,
    spinner_frame: usize,
    spinner_stop: Option<Arc<AtomicBool>>,
    exit_code: Option<i32>,
    ports_file: Option<PathBuf>,
    ports_file_before_modified: Option<SystemTime>,
    bound_ports: Option<BoundServerPorts>,
    stop_requested_at: Option<Instant>,
}

impl Default for ServerRun {
    fn default() -> Self {
        Self {
            id: 0,
            status: ServerStatus::Stopped,
            clean: false,
            args: server_args(false),
            launch_context: String::new(),
            server_identity: None,
            terminal: TerminalScreen::new(20, 80),
            runtime: None,
            spinner_frame: 0,
            spinner_stop: None,
            exit_code: None,
            ports_file: None,
            ports_file_before_modified: None,
            bound_ports: None,
            stop_requested_at: None,
        }
    }
}

impl ServerRun {
    fn new(
        id: u64,
        clean: bool,
        args: Vec<String>,
        launch_context: String,
        server_identity: ServerIdentity,
        ports_file: Option<PathBuf>,
        ports_file_before_modified: Option<SystemTime>,
    ) -> Self {
        Self {
            id,
            status: ServerStatus::Starting,
            clean,
            args,
            launch_context,
            server_identity: Some(server_identity),
            terminal: TerminalScreen::new(20, 80),
            runtime: None,
            spinner_frame: 0,
            spinner_stop: None,
            exit_code: None,
            ports_file,
            ports_file_before_modified,
            bound_ports: None,
            stop_requested_at: None,
        }
    }

    fn is_running(&self) -> bool {
        matches!(
            self.status,
            ServerStatus::Starting | ServerStatus::Running | ServerStatus::Stopping
        )
    }

    fn mark_spawned(&mut self) {
        self.status = ServerStatus::Running;
    }

    fn stop_spinner(&mut self) {
        if let Some(stop) = self.spinner_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerStatus {
    Stopped,
    Starting,
    Running,
    Stopping,
    Failed,
}

impl ServerStatus {
    fn title(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
struct ServerFormValues {
    system_memory_override: String,
    router_address: String,
    router_port: String,
    custom_request_port: String,
    mcp_port: String,
    ports_file: String,
    data_dir: String,
    agent_filesystem_root: String,
    clean: bool,
    yes: bool,
}

impl ServerFormValues {
    fn new(_config_dir: &str) -> Self {
        Self {
            system_memory_override: String::new(),
            router_address: String::new(),
            router_port: String::new(),
            custom_request_port: String::new(),
            mcp_port: String::new(),
            ports_file: String::new(),
            data_dir: String::new(),
            agent_filesystem_root: String::new(),
            clean: false,
            yes: false,
        }
    }
}

#[derive(Debug, Clone)]
struct ReplFormValues {
    language: String,
    stream_logs: bool,
    auto_imports: bool,
    post_deploy: PostDeployPolicy,
    yes: bool,
}

impl Default for ReplFormValues {
    fn default() -> Self {
        Self {
            language: "typescript".to_string(),
            stream_logs: true,
            auto_imports: true,
            post_deploy: PostDeployPolicy::None,
            yes: false,
        }
    }
}

#[derive(Debug, Clone)]
enum SessionReviewForm {
    Server {
        values: ServerFormValues,
        selected: usize,
        editing: Option<TextEditState>,
        restart: bool,
        error: Option<String>,
    },
    Repl {
        values: ReplFormValues,
        selected: usize,
        editing: Option<TextEditState>,
        restart: bool,
    },
}

impl SessionReviewForm {
    fn selected(&self) -> usize {
        match self {
            Self::Server { selected, .. } | Self::Repl { selected, .. } => *selected,
        }
    }

    fn field_count(&self) -> usize {
        self.fields().len()
    }

    fn set_selected(&mut self, value: usize) {
        match self {
            Self::Server { selected, .. } | Self::Repl { selected, .. } => *selected = value,
        }
    }

    fn fields(&self) -> &'static [ReviewField] {
        match self {
            Self::Server { .. } => SERVER_REVIEW_FIELDS,
            Self::Repl { .. } => REPL_REVIEW_FIELDS,
        }
    }

    fn selected_field(&self) -> ReviewField {
        self.fields()[self.selected()]
    }

    fn editing(&self) -> Option<&TextEditState> {
        match self {
            Self::Server { editing, .. } | Self::Repl { editing, .. } => editing.as_ref(),
        }
    }

    fn editing_mut(&mut self) -> Option<&mut TextEditState> {
        match self {
            Self::Server { editing, .. } | Self::Repl { editing, .. } => editing.as_mut(),
        }
    }

    fn take_editing(&mut self) -> Option<TextEditState> {
        match self {
            Self::Server { editing, .. } | Self::Repl { editing, .. } => editing.take(),
        }
    }

    fn clear_error(&mut self) {
        if let Self::Server { error, .. } = self {
            *error = None;
        }
    }
}

fn update_session_form_field(form: &mut SessionReviewForm) {
    let field = form.selected_field();
    match form {
        SessionReviewForm::Server {
            values, editing, ..
        } => match field {
            ReviewField::Clean => values.clean = !values.clean,
            ReviewField::Yes => values.yes = !values.yes,
            ReviewField::SystemMemory => {
                *editing = Some(TextEditState::new(&values.system_memory_override))
            }
            ReviewField::RouterAddress => {
                *editing = Some(TextEditState::new(&values.router_address))
            }
            ReviewField::RouterPort => *editing = Some(TextEditState::new(&values.router_port)),
            ReviewField::CustomRequestPort => {
                *editing = Some(TextEditState::new(&values.custom_request_port))
            }
            ReviewField::McpPort => *editing = Some(TextEditState::new(&values.mcp_port)),
            ReviewField::PortsFile => *editing = Some(TextEditState::new(&values.ports_file)),
            ReviewField::DataDirectory => *editing = Some(TextEditState::new(&values.data_dir)),
            ReviewField::AgentFilesystemRoot => {
                *editing = Some(TextEditState::new(&values.agent_filesystem_root))
            }
            _ => {}
        },
        SessionReviewForm::Repl {
            values, editing, ..
        } => match field {
            ReviewField::Yes => values.yes = !values.yes,
            ReviewField::Language => {
                *editing = Some(TextEditState::new(&values.language));
            }
            ReviewField::StreamLogs => values.stream_logs = !values.stream_logs,
            ReviewField::AutomaticImports => values.auto_imports = !values.auto_imports,
            ReviewField::PostDeploy => values.post_deploy = values.post_deploy.next(),
            _ => {}
        },
    }
}

fn apply_session_form_edit(form: &mut SessionReviewForm, field: ReviewField, value: String) {
    match form {
        SessionReviewForm::Server { values, .. } => match field {
            ReviewField::SystemMemory => values.system_memory_override = value,
            ReviewField::RouterAddress => values.router_address = value,
            ReviewField::RouterPort => values.router_port = value,
            ReviewField::CustomRequestPort => values.custom_request_port = value,
            ReviewField::McpPort => values.mcp_port = value,
            ReviewField::PortsFile => values.ports_file = value,
            ReviewField::DataDirectory => values.data_dir = value,
            ReviewField::AgentFilesystemRoot => values.agent_filesystem_root = value,
            _ => {}
        },
        SessionReviewForm::Repl { values, .. } => {
            if field == ReviewField::Language {
                values.language = value;
            }
        }
    }
}

fn validate_server_form(values: &ServerFormValues) -> Result<(), String> {
    for (label, value) in [
        ("router port", &values.router_port),
        ("custom request port", &values.custom_request_port),
        ("MCP port", &values.mcp_port),
    ] {
        if !value.trim().is_empty() && value.trim().parse::<u16>().is_err() {
            return Err(format!("{label} must be a number from 0 to 65535"));
        }
    }
    Ok(())
}

fn push_option(args: &mut Vec<String>, name: &str, value: &str) {
    if !value.trim().is_empty() {
        args.extend([name.to_string(), value.trim().to_string()]);
    }
}

fn server_args_from_values(values: &ServerFormValues) -> Vec<String> {
    let mut args = vec!["server".to_string(), "run".to_string()];
    push_option(
        &mut args,
        "--system-memory-override",
        &values.system_memory_override,
    );
    push_option(&mut args, "--router-addr", &values.router_address);
    push_option(&mut args, "--router-port", &values.router_port);
    push_option(
        &mut args,
        "--custom-request-port",
        &values.custom_request_port,
    );
    push_option(&mut args, "--mcp-port", &values.mcp_port);
    push_option(&mut args, "--ports-file", &values.ports_file);
    push_option(&mut args, "--data-dir", &values.data_dir);
    push_option(
        &mut args,
        "--agent-filesystem-root",
        &values.agent_filesystem_root,
    );
    if values.clean {
        args.push("--clean".to_string());
    }
    if values.yes {
        args.push("--yes".to_string());
    }
    args
}

fn repl_args_from_values(values: &ReplFormValues) -> Vec<String> {
    let mut args = vec!["repl".to_string()];
    push_option(&mut args, "--language", &values.language);
    if !values.stream_logs {
        args.push("--disable-stream".to_string());
    }
    if !values.auto_imports {
        args.push("--disable-auto-imports".to_string());
    }
    match values.post_deploy {
        PostDeployPolicy::None => {}
        PostDeployPolicy::UpdateAuto => {
            args.extend(["--update-agents".to_string(), "auto".to_string()])
        }
        PostDeployPolicy::UpdateManual => {
            args.extend(["--update-agents".to_string(), "manual".to_string()])
        }
        PostDeployPolicy::Redeploy => args.push("--redeploy-agents".to_string()),
        PostDeployPolicy::Reset => args.push("--reset".to_string()),
    }
    if values.yes {
        args.push("--yes".to_string());
    }
    args
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct BoundServerPorts {
    router_port: u16,
    custom_request_port: u16,
    mcp_port: u16,
}

struct ReplRun {
    status: ReplStatus,
    args: Vec<String>,
    launch_context: String,
    screen: TerminalScreen,
    runtime: Option<NestedCliRuntime>,
    exit_code: Option<i32>,
    last_error: Option<String>,
    stop_requested_at: Option<Instant>,
}

impl Default for ReplRun {
    fn default() -> Self {
        Self {
            status: ReplStatus::Stopped,
            args: vec!["repl".to_string()],
            launch_context: String::new(),
            screen: TerminalScreen::new(20, 80),
            runtime: None,
            exit_code: None,
            last_error: None,
            stop_requested_at: None,
        }
    }
}

impl ReplRun {
    fn new(args: Vec<String>, rows: u16, cols: u16, launch_context: String) -> Self {
        Self {
            status: ReplStatus::Starting,
            args,
            launch_context,
            screen: TerminalScreen::new(rows, cols),
            runtime: None,
            exit_code: None,
            last_error: None,
            stop_requested_at: None,
        }
    }

    fn is_running(&self) -> bool {
        matches!(
            self.status,
            ReplStatus::Starting | ReplStatus::Running | ReplStatus::Stopping
        )
    }
}

impl ReplState {
    fn is_running(&self) -> bool {
        self.run.is_running()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplStatus {
    Stopped,
    Starting,
    Running,
    Stopping,
    Failed,
}

impl ReplStatus {
    fn title(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Failed => "failed",
        }
    }
}

fn command_display(args: &[String]) -> String {
    let mut parts = vec!["golem".to_string()];
    parts.extend(args.iter().cloned());
    parts.join(" ")
}

fn server_args(clean: bool) -> Vec<String> {
    let mut args = vec!["server".to_string(), "run".to_string()];
    if clean {
        args.push("--clean".to_string());
    }
    args
}

fn fresh_bound_server_ports(run: &ServerRun) -> Option<BoundServerPorts> {
    let path = run.ports_file.as_ref()?;
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    if run
        .ports_file_before_modified
        .is_some_and(|before| modified <= before)
    {
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

fn agent_refresh_error(error: String, logs: Vec<String>) -> String {
    let error = plain_tui_text(&error);
    if logs.is_empty() {
        error
    } else {
        let logs = logs
            .iter()
            .map(|line| plain_tui_text(line))
            .collect::<Vec<_>>()
            .join("\n");
        format!("{error}\n{logs}")
    }
}

fn plain_tui_text(text: &str) -> String {
    strip_ansi_escapes::strip_str(text)
}

fn physical_ratio_delta(
    area: Rect,
    placement: layout::PanePlacement,
    direction: KeyCode,
    cells: u16,
) -> i16 {
    let total = match placement {
        layout::PanePlacement::Right => area.width,
        layout::PanePlacement::Bottom => area.height,
    }
    .max(1);
    let magnitude = cells.saturating_mul(100).div_ceil(total).max(1) as i16;
    match (placement, direction) {
        (layout::PanePlacement::Right, KeyCode::Left)
        | (layout::PanePlacement::Bottom, KeyCode::Up) => -magnitude,
        (layout::PanePlacement::Right, KeyCode::Right)
        | (layout::PanePlacement::Bottom, KeyCode::Down) => magnitude,
        _ => 0,
    }
}

fn apply_ratio_delta(ratio: u16, delta: i16) -> u16 {
    (ratio as i16 + delta).clamp(0, 100) as u16
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TuiPreferences {
    version: u32,
    dev_placement: String,
    dev_primary_ratio: u16,
    dev_secondary_ratio: u16,
    ops_panes: Vec<OpsPanePreference>,
    agent_columns: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OpsPanePreference {
    view: String,
    placement: String,
    primary_ratio: u16,
    secondary_ratio: u16,
    primary_index: u8,
}

impl TuiPreferences {
    const VERSION: u32 = 2;

    fn from_state(layout: &TuiLayoutState, table: &PaneTableState) -> Self {
        Self {
            version: Self::VERSION,
            dev_placement: layout.dev_placement.label().to_string(),
            dev_primary_ratio: layout.dev_primary_ratio,
            dev_secondary_ratio: layout.dev_secondary_ratio,
            ops_panes: layout::OpsLayoutId::ALL
                .into_iter()
                .map(|id| {
                    let state = layout.ops_panes(id);
                    OpsPanePreference {
                        view: id.key().to_string(),
                        placement: state.placement.label().to_string(),
                        primary_ratio: state.primary_ratio,
                        secondary_ratio: state.secondary_ratio,
                        primary_index: state.primary_index,
                    }
                })
                .collect(),
            agent_columns: table.visible_columns().to_vec(),
        }
    }

    fn apply(&self, layout: &mut TuiLayoutState, table: &mut PaneTableState) {
        if self.version != Self::VERSION {
            return;
        }
        layout.dev_placement =
            placement_from_preference(&self.dev_placement).unwrap_or(layout::PanePlacement::Right);
        layout.dev_primary_ratio = self.dev_primary_ratio.min(100);
        layout.dev_secondary_ratio = self.dev_secondary_ratio.min(100);
        for id in layout::OpsLayoutId::ALL {
            let Some(preference) = self.ops_panes.iter().find(|item| item.view == id.key()) else {
                continue;
            };
            layout.set_ops_panes(
                id,
                layout::OpsPaneLayoutState {
                    placement: placement_from_preference(&preference.placement)
                        .unwrap_or(layout::PanePlacement::Right),
                    primary_ratio: preference.primary_ratio.min(100),
                    secondary_ratio: preference.secondary_ratio.min(100),
                    primary_index: preference.primary_index.min(2),
                },
            );
        }
        table.restore_visible_columns(&AGENT_COLUMNS, &self.agent_columns);
    }
}

fn placement_from_preference(value: &str) -> Option<layout::PanePlacement> {
    match value {
        "right" => Some(layout::PanePlacement::Right),
        "bottom" => Some(layout::PanePlacement::Bottom),
        _ => None,
    }
}

fn tui_preferences_path(config_dir: &str) -> PathBuf {
    PathBuf::from(config_dir)
        .join("tui")
        .join("preferences.json")
}

fn load_tui_preferences(path: &std::path::Path) -> (Option<TuiPreferences>, Option<String>) {
    let content = match std::fs::read(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (None, None),
        Err(error) => {
            return (
                None,
                Some(format!("failed to read TUI preferences: {error}")),
            );
        }
    };
    match serde_json::from_slice::<TuiPreferences>(&content) {
        Ok(preferences) if preferences.version == TuiPreferences::VERSION => {
            (Some(preferences), None)
        }
        Ok(preferences) => (
            None,
            Some(format!(
                "unsupported TUI preference version {}",
                preferences.version
            )),
        ),
        Err(error) => (None, Some(format!("invalid TUI preferences: {error}"))),
    }
}

fn write_tui_preferences(
    path: &std::path::Path,
    preferences: &TuiPreferences,
) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("TUI preference path has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, serde_json::to_vec_pretty(preferences)?)?;
    std::fs::rename(temporary, path)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum PaletteScope {
    #[default]
    All,
    Context,
}

impl PaletteScope {
    fn next(self) -> Self {
        match self {
            Self::All => Self::Context,
            Self::Context => Self::All,
        }
    }

    fn previous(self) -> Self {
        self.next()
    }
}

#[derive(Debug, Clone, Default)]
struct CommandPalette {
    query: String,
    selected: usize,
    scope: PaletteScope,
}

impl CommandPalette {
    fn reset(&mut self) {
        self.query.clear();
        self.selected = 0;
    }

    fn push(&mut self, character: char) {
        self.query.push(character);
        self.selected = 0;
    }

    fn backspace(&mut self) {
        self.query.pop();
        self.selected = 0;
    }

    fn next(&mut self, action_count: usize) {
        if action_count > 0 {
            self.selected = (self.selected + 1) % action_count;
        }
    }

    fn previous(&mut self, action_count: usize) {
        if action_count > 0 {
            self.selected = (self.selected + action_count - 1) % action_count;
        }
    }
}

#[derive(Debug, Clone)]
struct ContextSwitcherState {
    targets: Vec<TuiContextTarget>,
    app_environments: Vec<TuiAppEnvironmentTarget>,
    mode: ContextPickerStep,
    selected: usize,
    generation: u64,
    switch_running: bool,
    environment_list_running: bool,
    environment_list_spinner_frame: usize,
    environment_list_spinner_stop: Option<Arc<AtomicBool>>,
    pending_key: Option<String>,
    selected_server_key: Option<String>,
    last_error: Option<String>,
    pending_action: Option<PendingContextSwitchAction>,
    waiting_for_dev_stop: bool,
}

impl ContextSwitcherState {
    fn new(mut targets: Vec<TuiContextTarget>) -> Self {
        targets.sort_by_key(|target| context_target_group(target).order());
        let selected = targets
            .iter()
            .position(|target| target.is_current)
            .unwrap_or(0);
        Self {
            targets,
            app_environments: Vec::new(),
            mode: ContextPickerStep::Targets,
            selected,
            generation: 0,
            switch_running: false,
            environment_list_running: false,
            environment_list_spinner_frame: 0,
            environment_list_spinner_stop: None,
            pending_key: None,
            selected_server_key: None,
            last_error: None,
            pending_action: None,
            waiting_for_dev_stop: false,
        }
    }

    fn selected_target(&self) -> Option<&TuiContextTarget> {
        self.targets.get(self.selected)
    }

    fn selected_app_environment(&self) -> Option<&TuiAppEnvironmentTarget> {
        self.app_environments.get(self.selected)
    }

    fn row_count(&self) -> usize {
        match self.mode {
            ContextPickerStep::Targets => self.targets.len(),
            ContextPickerStep::AppEnvironments => self.app_environments.len(),
        }
    }

    fn clamp_selection(&mut self) {
        self.selected = self.selected.min(self.row_count().saturating_sub(1));
    }

    fn next(&mut self) {
        let count = self.row_count();
        if count > 0 {
            self.selected = (self.selected + 1) % count;
        }
    }

    fn previous(&mut self) {
        let count = self.row_count();
        if count > 0 {
            self.selected = (self.selected + count - 1) % count;
        }
    }

    fn show_targets(&mut self) {
        self.mode = ContextPickerStep::Targets;
        self.selected = self
            .targets
            .iter()
            .position(|target| target.is_current)
            .unwrap_or(0);
        self.app_environments.clear();
        self.selected_server_key = None;
    }

    fn stop_environment_list_spinner(&mut self) {
        if let Some(stop) = self.environment_list_spinner_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }

    fn show_app_environments(
        &mut self,
        server_key: String,
        app_environments: Vec<TuiAppEnvironmentTarget>,
    ) {
        self.mode = ContextPickerStep::AppEnvironments;
        self.selected_server_key = Some(server_key);
        self.app_environments = app_environments;
        self.selected = 0;
    }
}

#[derive(Debug, Clone)]
enum PendingContextSwitchAction {
    Switch(ContextSwitchRequest),
    LoadEnvironments { target: TuiContextTarget },
}

#[derive(Debug, Clone)]
struct ContextSwitchRequest {
    global_flags: GolemCliGlobalFlags,
    environment_reference: Option<EnvironmentReference>,
    server_identity: ServerIdentity,
    dev_eligible: bool,
}

pub(super) struct ContextSwitchResult {
    context: Arc<Context>,
    request: ContextSwitchRequest,
}

#[derive(Debug, Clone)]
struct AuthPromptState {
    url: String,
}

#[derive(Debug, Clone)]
struct TuiContextTarget {
    key: String,
    server_identity: ServerIdentity,
    label: String,
    detail: String,
    kind: TuiContextTargetKind,
    global_flags: GolemCliGlobalFlags,
    error: Option<String>,
    is_current: bool,
}

impl TuiContextTarget {
    fn error(error: String) -> Self {
        Self {
            key: "error".to_string(),
            server_identity: ServerIdentity::Unavailable,
            label: "Context discovery error".to_string(),
            detail: String::new(),
            kind: TuiContextTargetKind::Error,
            global_flags: GolemCliGlobalFlags::default(),
            error: Some(plain_tui_text(&error)),
            is_current: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ContextPickerStep {
    Targets,
    AppEnvironments,
}

#[derive(Debug, Clone)]
enum TuiContextTargetKind {
    ManifestAppContext { app: String, environment: String },
    ServerTarget { source: TuiServerTargetSource },
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TuiServerTargetSource {
    ManifestEnvironment,
    Builtin,
    Profile,
    LaunchSelector,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TuiContextTargetGroup {
    ManifestEnvironments,
    Servers,
    Other,
}

impl TuiContextTargetGroup {
    fn label(self) -> &'static str {
        match self {
            Self::ManifestEnvironments => "Manifest Environments",
            Self::Servers => "Servers",
            Self::Other => "Other",
        }
    }

    fn order(self) -> usize {
        match self {
            Self::ManifestEnvironments => 0,
            Self::Servers => 1,
            Self::Other => 2,
        }
    }
}

fn context_target_group(target: &TuiContextTarget) -> TuiContextTargetGroup {
    match target.kind {
        TuiContextTargetKind::ManifestAppContext { .. } => {
            TuiContextTargetGroup::ManifestEnvironments
        }
        TuiContextTargetKind::ServerTarget { .. } => TuiContextTargetGroup::Servers,
        TuiContextTargetKind::Error => TuiContextTargetGroup::Other,
    }
}

#[derive(Debug, Clone)]
struct TuiAppEnvironmentTarget {
    label: String,
    detail: String,
    server_identity: ServerIdentity,
    server_label: String,
    server_flags: GolemCliGlobalFlags,
    environment_reference: Option<EnvironmentReference>,
    app: Option<String>,
    environment: Option<String>,
    dev_eligible: bool,
    error: Option<String>,
    is_current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ServerIdentity {
    Local,
    Named(String),
    Unavailable,
}

impl ServerIdentity {
    fn from_context(context: &TuiContextInfo) -> Self {
        if context.uses_local_server {
            Self::Local
        } else if context.server == "cloud" || context.server.contains("golem.cloud") {
            Self::Named("cloud".to_string())
        } else {
            Self::Named(context.server.clone())
        }
    }

    fn from_server(server: Option<&Server>) -> Self {
        match server {
            None | Some(Server::Builtin(BuiltinServer::Local)) => Self::Local,
            Some(Server::Builtin(BuiltinServer::Cloud)) => Self::Named("cloud".to_string()),
            Some(Server::Custom(custom)) => Self::Named(custom.url.to_string()),
        }
    }
}

#[derive(Debug, Clone)]
struct SelectedTarget {
    context: TuiContextInfo,
    cli_args: Vec<String>,
    environment_reference: Option<EnvironmentReference>,
    server_identity: ServerIdentity,
}

impl SelectedTarget {
    fn from_context(context: &Context, flags: &GolemCliGlobalFlags) -> Self {
        let context = TuiContextInfo::from_context(context);
        let server_identity = ServerIdentity::from_context(&context);
        Self {
            context,
            cli_args: context_args_from_flags(flags),
            environment_reference: None,
            server_identity,
        }
    }
}

#[derive(Debug, Clone)]
struct TuiContextInfo {
    application: String,
    environment: String,
    server: String,
    config_dir: String,
    uses_local_server: bool,
    dev_eligible: bool,
}

impl TuiContextInfo {
    fn from_context(ctx: &Context) -> Self {
        Self::from_selected(ctx, None, true)
    }

    fn from_selected(
        ctx: &Context,
        environment_reference: Option<&EnvironmentReference>,
        dev_eligible: bool,
    ) -> Self {
        let manifest_environment = ctx.selected_manifest_environment();
        let (application, environment) = match environment_reference {
            Some(EnvironmentReference::ApplicationEnvironment {
                application_name,
                environment_name,
            })
            | Some(EnvironmentReference::AccountApplicationEnvironment {
                application_name,
                environment_name,
                ..
            }) => (application_name.0.clone(), environment_name.0.clone()),
            Some(EnvironmentReference::Environment { environment_name }) => (
                manifest_environment
                    .map(|environment| environment.application_name.0.clone())
                    .unwrap_or_else(|| "manifest application".to_string()),
                environment_name.0.clone(),
            ),
            None => (
                manifest_environment
                    .map(|environment| environment.application_name.0.clone())
                    .unwrap_or_else(|| "no application manifest".to_string()),
                manifest_environment
                    .map(|environment| environment.environment_name.0.clone())
                    .unwrap_or_else(|| "profile/default".to_string()),
            ),
        };
        let server = manifest_environment
            .map(|environment| {
                environment
                    .environment
                    .server
                    .as_ref()
                    .map(format_server)
                    .unwrap_or_else(|| "local".to_string())
            })
            .unwrap_or_else(|| ctx.worker_service_url().to_string());

        Self {
            application,
            environment,
            server,
            config_dir: ctx.config_dir().display().to_string(),
            uses_local_server: ctx.uses_local_server(),
            dev_eligible,
        }
    }

    fn short_label(&self) -> String {
        if self.application == "no application manifest" {
            format!("profile:{}", self.environment)
        } else {
            format!("{}:{}", self.application, self.environment)
        }
    }

    fn capability(&self, view: DevView) -> Result<(), &'static str> {
        match view {
            DevView::BuildDeploy if !self.dev_eligible => {
                Err("requires a manifest-backed application")
            }
            DevView::BuildDeploy if !self.uses_local_server => {
                Err("remote Dev mutations are not enabled in this slice")
            }
            DevView::Server if !self.uses_local_server => Err("requires a local server target"),
            DevView::Repl if !self.dev_eligible => {
                Err("requires a selected application environment")
            }
            _ => Ok(()),
        }
    }
}

fn context_target_marker(target: &TuiContextTarget) -> Option<String> {
    if target.is_current {
        return Some("current".to_string());
    }
    match &target.kind {
        TuiContextTargetKind::ManifestAppContext { app, environment } => {
            let scope = format!("{app}/{environment}");
            if target.label.contains(&scope) || target.detail.contains(&scope) {
                None
            } else {
                Some(scope)
            }
        }
        TuiContextTargetKind::ServerTarget { source } => match source {
            TuiServerTargetSource::ManifestEnvironment => Some("manifest server".to_string()),
            TuiServerTargetSource::Builtin => Some("built-in".to_string()),
            TuiServerTargetSource::Profile => Some("profile".to_string()),
            TuiServerTargetSource::LaunchSelector => Some("launch".to_string()),
        },
        TuiContextTargetKind::Error => Some("error".to_string()),
    }
}

fn app_environment_marker(target: &TuiAppEnvironmentTarget) -> Option<String> {
    if target.is_current {
        Some("current".to_string())
    } else if target.error.is_some() {
        Some("error".to_string())
    } else if !target.dev_eligible {
        Some("ops-only".to_string())
    } else if target.app.is_none() || target.environment.is_none() {
        Some("server only".to_string())
    } else {
        None
    }
}

fn format_server(server: &Server) -> String {
    match server {
        Server::Builtin(BuiltinServer::Local) => "local".to_string(),
        Server::Builtin(BuiltinServer::Cloud) => "cloud".to_string(),
        Server::Custom(custom) => custom.url.to_string(),
    }
}

fn context_targets_from_launch(launch: &TuiLaunchConfig) -> anyhow::Result<Vec<TuiContextTarget>> {
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    let current_context = TuiContextInfo::from_context(launch.initial_context.as_ref());

    let app_source_mode = app_source_mode_from_global_flags(&launch.base_flags);
    let preload =
        ApplicationContext::preload_application(app_source_mode, launch.base_flags.dev_mode)?;
    if let Some(application) = preload.application_preload {
        let application_name = application.application_name.value.0.clone();
        for (environment_name, environment) in application.environments {
            let server_identity = ServerIdentity::from_server(environment.server.as_ref());
            let mut flags = context_flags_base(&launch.base_flags);
            flags.environment = Some(EnvironmentReference::Environment {
                environment_name: environment_name.clone(),
            });
            push_context_target(
                &mut targets,
                &mut seen,
                mark_current_context_target(
                    TuiContextTarget {
                        key: format!("manifest:{}", environment_name.0),
                        server_identity: server_identity.clone(),
                        label: format!("{}/{}", application_name, environment_name.0),
                        detail: format!(
                            "server: {}",
                            environment
                                .server
                                .as_ref()
                                .map(format_server)
                                .unwrap_or_else(|| "local".to_string())
                        ),
                        kind: TuiContextTargetKind::ManifestAppContext {
                            app: application_name.clone(),
                            environment: environment_name.0.clone(),
                        },
                        global_flags: flags,
                        error: None,
                        is_current: false,
                    },
                    &current_context,
                ),
            );

            if matches!(environment.server, Some(Server::Custom(_))) {
                let mut server_flags = context_flags_base(&launch.base_flags);
                server_flags.environment = Some(EnvironmentReference::Environment {
                    environment_name: environment_name.clone(),
                });
                let server_detail = environment
                    .server
                    .as_ref()
                    .map(format_server)
                    .unwrap_or_else(|| "local".to_string());
                push_context_target(
                    &mut targets,
                    &mut seen,
                    mark_current_context_target(
                        TuiContextTarget {
                            key: format!(
                                "server:manifest:{}:{}",
                                environment_name.0, server_detail
                            ),
                            server_identity: server_identity.clone(),
                            label: format!("Manifest {} server", environment_name.0),
                            detail: server_detail,
                            kind: TuiContextTargetKind::ServerTarget {
                                source: TuiServerTargetSource::ManifestEnvironment,
                            },
                            global_flags: server_flags,
                            error: None,
                            is_current: false,
                        },
                        &current_context,
                    ),
                );
            }
        }
    }

    let mut local_flags = context_flags_base(&launch.base_flags);
    local_flags.local = true;
    push_context_target(
        &mut targets,
        &mut seen,
        mark_current_context_target(
            TuiContextTarget {
                key: "server:builtin:local".to_string(),
                server_identity: ServerIdentity::Local,
                label: "Built-in local".to_string(),
                detail: "server".to_string(),
                kind: TuiContextTargetKind::ServerTarget {
                    source: TuiServerTargetSource::Builtin,
                },
                global_flags: local_flags,
                error: None,
                is_current: false,
            },
            &current_context,
        ),
    );

    let mut cloud_flags = context_flags_base(&launch.base_flags);
    cloud_flags.cloud = true;
    push_context_target(
        &mut targets,
        &mut seen,
        mark_current_context_target(
            TuiContextTarget {
                key: "server:builtin:cloud".to_string(),
                server_identity: ServerIdentity::Named("cloud".to_string()),
                label: "Built-in cloud".to_string(),
                detail: "server".to_string(),
                kind: TuiContextTargetKind::ServerTarget {
                    source: TuiServerTargetSource::Builtin,
                },
                global_flags: cloud_flags,
                error: None,
                is_current: false,
            },
            &current_context,
        ),
    );

    let config = Config::from_dir(&launch.base_flags.config_dir())?;
    let mut profile_names = config.profiles.keys().cloned().collect::<Vec<_>>();
    profile_names.sort();
    for profile_name in profile_names {
        if profile_name.is_builtin() {
            continue;
        }
        let mut flags = context_flags_base(&launch.base_flags);
        flags.profile = Some(profile_name.clone());
        push_context_target(
            &mut targets,
            &mut seen,
            mark_current_context_target(
                TuiContextTarget {
                    key: format!("server:profile:{}", profile_name.0),
                    server_identity: ServerIdentity::Named(format!("profile:{}", profile_name.0)),
                    label: format!("Profile {}", profile_name.0),
                    detail: "configured".to_string(),
                    kind: TuiContextTargetKind::ServerTarget {
                        source: TuiServerTargetSource::Profile,
                    },
                    global_flags: flags,
                    error: None,
                    is_current: false,
                },
                &current_context,
            ),
        );
    }

    if launch.base_flags.environment.is_some()
        || launch.base_flags.local
        || launch.base_flags.cloud
        || launch.base_flags.profile.is_some()
    {
        push_context_target(
            &mut targets,
            &mut seen,
            mark_current_context_target(
                TuiContextTarget {
                    key: "server:launch".to_string(),
                    server_identity: ServerIdentity::from_context(&current_context),
                    label: "Launch selector server".to_string(),
                    detail: "resolved launch flags and environment overrides".to_string(),
                    kind: TuiContextTargetKind::ServerTarget {
                        source: TuiServerTargetSource::LaunchSelector,
                    },
                    global_flags: launch.base_flags.clone(),
                    error: None,
                    is_current: false,
                },
                &current_context,
            ),
        );
    }

    Ok(targets)
}

fn mark_current_context_target(
    mut target: TuiContextTarget,
    current_context: &TuiContextInfo,
) -> TuiContextTarget {
    target.is_current = target_matches_selected_context(
        &target,
        current_context,
        &ServerIdentity::from_context(current_context),
    );
    target
}

fn target_matches_selected_context(
    target: &TuiContextTarget,
    current_context: &TuiContextInfo,
    server_identity: &ServerIdentity,
) -> bool {
    match &target.kind {
        TuiContextTargetKind::ManifestAppContext { app, environment } => {
            current_context.application == *app
                && current_context.environment == *environment
                && &target.server_identity == server_identity
        }
        TuiContextTargetKind::ServerTarget { .. } => {
            current_context.application == "no application manifest"
                && &target.server_identity == server_identity
        }
        TuiContextTargetKind::Error => false,
    }
}

fn push_context_target(
    targets: &mut Vec<TuiContextTarget>,
    seen: &mut HashSet<String>,
    target: TuiContextTarget,
) {
    if seen.insert(target.key.clone()) {
        targets.push(target);
    }
}

fn app_environment_targets_from_details(
    server_target: &TuiContextTarget,
    environments: Vec<EnvironmentWithDetails>,
    current_context: &TuiContextInfo,
    current_server_identity: &ServerIdentity,
) -> Vec<TuiAppEnvironmentTarget> {
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    for environment in environments {
        let application_name = environment.application.name;
        let environment_name = environment.environment.name;
        let key = format!(
            "{}:app-env:{}:{}",
            server_target.key, application_name.0, environment_name.0
        );
        if !seen.insert(key.clone()) {
            continue;
        }
        let is_current = current_context.application == application_name.0
            && current_context.environment == environment_name.0
            && &server_target.server_identity == current_server_identity;
        let dev_eligible = current_context.dev_eligible && is_current;
        let deployment = environment
            .environment
            .current_deployment
            .as_ref()
            .map(|deployment| {
                format!(
                    "deployment r{} v{}",
                    deployment.deployment_revision.get(),
                    deployment.deployment_version.0
                )
            })
            .unwrap_or_else(|| "no current deployment".to_string());
        targets.push(TuiAppEnvironmentTarget {
            label: format!("{}/{}", application_name.0, environment_name.0),
            detail: format!("{} via {}", deployment, server_target.label),
            server_identity: server_target.server_identity.clone(),
            server_label: server_target.label.clone(),
            server_flags: server_target.global_flags.clone(),
            environment_reference: Some(EnvironmentReference::ApplicationEnvironment {
                application_name: application_name.clone(),
                environment_name: environment_name.clone(),
            }),
            app: Some(application_name.0),
            environment: Some(environment_name.0),
            dev_eligible,
            error: None,
            is_current,
        });
    }
    if targets.is_empty() {
        targets.push(TuiAppEnvironmentTarget {
            label: "No visible app environments".to_string(),
            detail: "This server returned no environments for the active credentials".to_string(),
            server_identity: server_target.server_identity.clone(),
            server_label: server_target.label.clone(),
            server_flags: server_target.global_flags.clone(),
            environment_reference: None,
            app: None,
            environment: None,
            dev_eligible: false,
            error: Some("no visible app environments".to_string()),
            is_current: false,
        });
    }
    targets
}

fn context_flags_base(base_flags: &GolemCliGlobalFlags) -> GolemCliGlobalFlags {
    let mut flags = base_flags.clone();
    flags.environment = None;
    flags.local = false;
    flags.cloud = false;
    flags.profile = None;
    flags
}

fn local_server_args_from_launch_flags(base_flags: &GolemCliGlobalFlags) -> Vec<String> {
    context_args_from_flags(&context_flags_base(base_flags))
}

fn app_source_mode_from_global_flags(global_flags: &GolemCliGlobalFlags) -> ApplicationSourceMode {
    if global_flags.disable_app_manifest_discovery {
        ApplicationSourceMode::None
    } else {
        global_flags
            .app_manifest_path
            .clone()
            .map(ApplicationSourceMode::ByRootManifest)
            .unwrap_or(ApplicationSourceMode::Automatic)
    }
}

fn context_args_from_flags(flags: &GolemCliGlobalFlags) -> Vec<String> {
    let mut args = vec![
        "--config-dir".to_string(),
        flags.config_dir().display().to_string(),
    ];

    if let Some(environment) = &flags.environment {
        args.push("--environment".to_string());
        args.push(environment.to_string());
    }
    if flags.local {
        args.push("--local".to_string());
    }
    if flags.cloud {
        args.push("--cloud".to_string());
    }
    if let Some(profile) = &flags.profile {
        args.push("--profile".to_string());
        args.push(profile.to_string());
    }
    if let Some(app_manifest_path) = &flags.app_manifest_path {
        args.push("--app-manifest-path".to_string());
        args.push(app_manifest_path.display().to_string());
    }
    if flags.disable_app_manifest_discovery {
        args.push("--disable-app-manifest-discovery".to_string());
    }
    if flags.dev_mode {
        args.push("--dev-mode".to_string());
    }
    args
}

mod render;
use render::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ActionId {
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
enum ActionCategory {
    GoTo,
    Run,
    View,
    Explore,
    Tui,
}

impl ActionCategory {
    fn label(self) -> &'static str {
        match self {
            Self::GoTo => "go to",
            Self::Run => "run",
            Self::View => "view",
            Self::Explore => "explore",
            Self::Tui => "tui",
        }
    }

    fn order(self) -> u8 {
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
enum PalettePlacement {
    Context(Workspace),
    ContextAndGlobal(Workspace),
    Global,
}

impl PalettePlacement {
    fn visible_in(self, scope: PaletteScope, workspace: Workspace) -> bool {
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
enum ActionExecution {
    Internal,
    Direct,
    NestedCli,
    ViewNavigation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionRisk {
    ReadOnly,
    RoutineWrite,
    Disruptive,
    Destructive,
}

#[derive(Debug, Clone, Copy)]
struct ActionDefinition {
    id: ActionId,
    label: &'static str,
    description: &'static str,
    shortcut: Option<&'static str>,
    category: ActionCategory,
    palette_placement: PalettePlacement,
    #[allow(dead_code)]
    execution_kind: ActionExecution,
    palette_visible: bool,
}

impl ActionDefinition {
    #[allow(dead_code)]
    fn leader_path(self) -> Option<&'static str> {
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

    fn risk(self) -> ActionRisk {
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
enum ActionAvailability {
    Available,
    Unavailable(&'static str),
}

impl ActionAvailability {
    fn is_unavailable(self) -> bool {
        matches!(self, Self::Unavailable(_))
    }
}

const ACTIONS: &[ActionDefinition] = &[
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

fn action(id: ActionId) -> &'static ActionDefinition {
    ACTIONS
        .iter()
        .find(|action| action.id == id)
        .expect("registered action")
}

fn palette_actions(scope: PaletteScope, app: &TuiApp) -> Vec<ActionDefinition> {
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

fn action_visible_for_state(id: ActionId, app: &TuiApp) -> bool {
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

const PALETTE_FUZZY_RESULT_LIMIT: usize = 5;
const PALETTE_FUZZY_EXTRA_SPAN: usize = 3;

#[derive(Debug, Clone)]
struct PaletteMatch {
    action: ActionDefinition,
    rank: u8,
    score: i64,
    registry_index: usize,
    label_matches: Vec<usize>,
    shortcut_matches: Vec<usize>,
    description_matches: Vec<usize>,
    category_matched: bool,
}

fn palette_action_description(app: &TuiApp, action: &ActionDefinition) -> String {
    match app.action_availability(action) {
        ActionAvailability::Available => action.description.to_string(),
        ActionAvailability::Unavailable(reason) => format!("Unavailable — {reason}"),
    }
}

fn ranked_palette_actions(query: &str, scope: PaletteScope, app: &TuiApp) -> Vec<PaletteMatch> {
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

fn structured_palette_match(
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

fn fuzzy_palette_matches(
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

fn substring_match_indices(text: &str, query: &str) -> Option<Vec<usize>> {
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

fn word_prefix_match_indices(text: &str, query_tokens: &[&str]) -> Option<Vec<usize>> {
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

fn indexed_words(text: &str) -> Vec<(String, Vec<usize>)> {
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

fn normalize_match_indices(indices: &mut Vec<usize>) {
    indices.sort_unstable();
    indices.dedup();
}

fn filtered_actions(query: &str, scope: PaletteScope, app: &TuiApp) -> Vec<ActionDefinition> {
    ranked_palette_actions(query, scope, app)
        .into_iter()
        .map(|matched| matched.action)
        .collect()
}

#[cfg(test)]
mod tests;
