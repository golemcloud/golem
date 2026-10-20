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

pub(super) fn theme() -> crate::tui::visual::TuiVisualStyle {
    active_style()
}

pub(super) fn render(frame: &mut Frame<'_>, app: &TuiApp) {
    render_styled(frame, app, &TuiVisualStyle::production());
}

pub(super) fn render_styled(frame: &mut Frame<'_>, app: &TuiApp, visual: &TuiVisualStyle) {
    with_style(visual, || render_tree(frame, app));
}

fn render_tree(frame: &mut Frame<'_>, app: &TuiApp) {
    let context_picker_rows = context_picker_layout_rows(&app.context_switcher);
    let snapshot = layout::compute(LayoutInput {
        area: frame.area(),
        active_workspace: app.active_workspace,
        dev_primary: app.dev_primary,
        focused_dev_view: app.dev_focus,
        mode: app.mode.current(),
        context_picker_rows,
        context_picker_selected: app.context_switcher.selected,
        context_picker_prefix_height: context_picker_prefix_height(&app.context_switcher),
        ops_details_visible: app.ops_details_requested(),
        ops_layout_id: app.ops_layout_id(),
        dev_session_status_widths: footer_session_status_widths(app, frame.area().width),
        layout: app.layout.clone(),
    });
    app.geometry.update(snapshot.clone());

    render_shell_header(frame, snapshot.header, app);

    match app.active_workspace {
        Workspace::Dev => render_dev_workspace(frame, snapshot.workspace_body, app),
        Workspace::Ops => render_ops_workspace(frame, snapshot.workspace_body, app),
    }
    render_shell_footer(frame, snapshot.footer, app);

    match app.mode.current() {
        InteractionMode::Normal => {}
        InteractionMode::Leader => {}
        InteractionMode::Layout => {}
        InteractionMode::Jobs => render_jobs(frame, app),
        InteractionMode::QuitBlocked => render_quit_blocked(frame, app),
        InteractionMode::ContextPicker => render_context_picker(frame, app),
        InteractionMode::ContextSwitchConfirm => render_context_switch_confirm(frame, app),
        InteractionMode::AgentFilter => {}
        InteractionMode::AgentDatasetFilter => render_agent_dataset_filter(frame, app),
        InteractionMode::AgentColumns => render_agent_columns(frame, app),
        InteractionMode::AgentActions => render_agent_actions(frame, app),
        InteractionMode::OplogFilter => {}
        InteractionMode::MetricsRange => render_metrics_range_form(frame, app),
        InteractionMode::CommandForm => render_command_form(frame, app),
        InteractionMode::SessionForm => render_session_form(frame, app),
        InteractionMode::TerminalInput => {}
        InteractionMode::TerminalScrollback => {}
        InteractionMode::SshInput => {}
        InteractionMode::Palette => render_palette(frame, app),
        InteractionMode::Help => render_help(frame, app),
    }
}

mod ops;
#[cfg(test)]
pub(super) use ops::build_ops_agent_details_lines;
use ops::fit_middle;
pub(super) use ops::{
    datetime_from_unix_nanos, format_metrics_range_input, metric_bucket_range,
    metrics_cursor_timestamp, parse_metrics_range, render_ops_workspace,
};

fn render_shell_header(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    ContextHeader {
        pairs: &[
            ContextPair {
                value: &app.selected_target.context.application,
            },
            ContextPair {
                value: &app.selected_target.context.environment,
            },
            ContextPair {
                value: &app.selected_target.context.server,
            },
        ],
    }
    .render(frame, area, &theme());
}

#[derive(Clone, Copy)]
struct FooterSessionPresentation {
    view: DevView,
    name: &'static str,
    state: Option<&'static str>,
    kind: StatusKind,
}

impl FooterSessionPresentation {
    fn width(self) -> u16 {
        let state_width = self
            .state
            .map_or(0, |state| 1 + UnicodeWidthStr::width(state));
        (UnicodeWidthStr::width(self.name) + 2 + state_width) as u16
    }
}

fn footer_session_presentations(app: &TuiApp, width: u16) -> Vec<FooterSessionPresentation> {
    if width < 40 {
        return Vec::new();
    }
    let show_state = width >= layout::SHELL_COMPACT_WIDTH;
    vec![
        FooterSessionPresentation {
            view: DevView::Server,
            name: "Server",
            state: show_state.then_some(app.server.run.status.title()),
            kind: server_status_kind(app.server.run.status),
        },
        FooterSessionPresentation {
            view: DevView::Repl,
            name: "REPL",
            state: show_state.then_some(app.repl.run.status.title()),
            kind: repl_status_kind(app.repl.run.status),
        },
    ]
}

pub(super) fn footer_session_status_widths(app: &TuiApp, width: u16) -> [u16; 2] {
    let presentations = footer_session_presentations(app, width);
    if let [server, repl] = presentations.as_slice() {
        [server.width(), repl.width()]
    } else {
        [0, 0]
    }
}

fn render_shell_footer(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    if area.height == 0 {
        return;
    }
    let rows = (area.y..area.bottom())
        .map(|y| Rect::new(area.x, y, area.width, 1))
        .collect::<Vec<_>>();
    let workspace_items = [
        WorkspaceItem {
            key: "",
            label: "Dev",
            active: app.active_workspace == Workspace::Dev,
        },
        WorkspaceItem {
            key: "",
            label: "Ops",
            active: app.active_workspace == Workspace::Ops,
        },
    ];
    WorkspaceSelector {
        items: &workspace_items,
        junctions: &[],
    }
    .render(frame, rows[0], &theme());
    let status_items = footer_session_presentations(app, area.width)
        .into_iter()
        .filter_map(|presentation| {
            app.geometry
                .region(RegionKind::DevSessionStatus(presentation.view))
                .map(|status_area| FooterStatusItem {
                    name: presentation.name,
                    state: presentation.state,
                    kind: presentation.kind,
                    area: status_area,
                })
        })
        .collect::<Vec<_>>();
    FooterStatusCluster {
        items: &status_items,
    }
    .render(frame, &theme());

    if app.mode == InteractionMode::Leader {
        let items = leader_key_hints(app);
        for (index, row) in rows.iter().enumerate().skip(1) {
            ShortcutRow {
                items: if index == 1 { &items } else { &[] },
                active: true,
                left_glyph: if index + 1 == rows.len() {
                    "└"
                } else {
                    "│"
                },
                fallback: None,
            }
            .render(frame, *row, &theme());
        }
        return;
    }

    if app.mode == InteractionMode::TerminalInput {
        let items = [
            KeyHint {
                key: "ctrl+x",
                label: "TUI control",
            },
            KeyHint {
                key: "all other keys",
                label: "Nested CLI",
            },
        ];
        for (index, row) in rows.iter().enumerate().skip(1) {
            ShortcutRow {
                items: if index == 1 { &items } else { &[] },
                active: true,
                left_glyph: if index + 1 == rows.len() {
                    "└"
                } else {
                    "│"
                },
                fallback: Some(items[0]),
            }
            .render(frame, *row, &theme());
        }
        return;
    }

    if app.mode == InteractionMode::SshInput {
        let items = [
            KeyHint {
                key: "enter",
                label: "Run command",
            },
            KeyHint {
                key: "ctrl+c",
                label: "Cancel command",
            },
            KeyHint {
                key: "↑ / ↓",
                label: "History",
            },
            KeyHint {
                key: "esc",
                label: "TUI control",
            },
            KeyHint {
                key: "ctrl+p",
                label: "Commands",
            },
        ];
        for (index, row) in rows.iter().enumerate().skip(1) {
            ShortcutRow {
                items: if index == 1 { &items } else { &[] },
                active: true,
                left_glyph: if index + 1 == rows.len() {
                    "└"
                } else {
                    "│"
                },
                fallback: Some(items[0]),
            }
            .render(frame, *row, &theme());
        }
        return;
    }

    let global = [
        KeyHint {
            key: "ctrl+x",
            label: "Menu",
        },
        KeyHint {
            key: "ctrl+p",
            label: "Commands",
        },
        KeyHint {
            key: "ctrl+h",
            label: "Help",
        },
        KeyHint {
            key: "ctrl+q",
            label: "Quit",
        },
    ];
    if let Some(row) = rows.get(1) {
        ShortcutRow {
            items: &global,
            active: false,
            left_glyph: if rows.len() == 2 { "└" } else { "│" },
            fallback: Some(global[0]),
        }
        .render(frame, *row, &theme());
    }
    if let Some(row) = rows.get(2) {
        let dev = [
            KeyHint {
                key: "tab / shift+tab",
                label: "Focus pane",
            },
            KeyHint {
                key: "ctrl+x l",
                label: "Layout",
            },
            KeyHint {
                key: "ctrl+x a",
                label: "Commands",
            },
        ];
        let dev_terminal = [
            KeyHint {
                key: "enter",
                label: "CLI input",
            },
            KeyHint {
                key: "pageup",
                label: "Scrollback",
            },
            KeyHint {
                key: "tab / shift+tab",
                label: "Focus pane",
            },
            KeyHint {
                key: "ctrl+x a",
                label: "Commands",
            },
        ];
        let ops = [
            KeyHint {
                key: "type",
                label: "Find loaded",
            },
            KeyHint {
                key: "enter",
                label: "Open subject",
            },
            KeyHint {
                key: "tab / shift+tab",
                label: "Focus pane",
            },
            KeyHint {
                key: "ctrl+x l",
                label: "Layout",
            },
            KeyHint {
                key: "ctrl+x a",
                label: "Commands",
            },
        ];
        let deployment_history = [
            KeyHint {
                key: "↑/↓",
                label: "Select revision",
            },
            KeyHint {
                key: "enter",
                label: "Open revision",
            },
            KeyHint {
                key: "ctrl+a",
                label: "All history",
            },
            KeyHint {
                key: "ctrl+r",
                label: "Refresh",
            },
        ];
        let deployment_revision = [
            KeyHint {
                key: "tab / shift+tab",
                label: "Focus pane",
            },
            KeyHint {
                key: "↑/↓",
                label: "Select / scroll",
            },
            KeyHint {
                key: "enter",
                label: "Compare predecessor",
            },
            KeyHint {
                key: "esc",
                label: "Back",
            },
            KeyHint {
                key: "ctrl+r",
                label: "Refresh",
            },
        ];
        let ssh = [
            KeyHint {
                key: "enter",
                label: "Run / continue",
            },
            KeyHint {
                key: "ctrl+enter",
                label: "Run now",
            },
            KeyHint {
                key: "tab",
                label: "Complete (durable helper)",
            },
            KeyHint {
                key: "alt+←/→",
                label: "Move by word",
            },
            KeyHint {
                key: "ctrl+x",
                label: "TUI menu",
            },
        ];
        let deployment_compare = [
            KeyHint {
                key: "tab",
                label: "Base / target",
            },
            KeyHint {
                key: "←/→",
                label: "Choose revision",
            },
            KeyHint {
                key: "↑/↓",
                label: "Select change",
            },
            KeyHint {
                key: "esc",
                label: "Back",
            },
        ];
        let dev_layout_mode = [
            KeyHint {
                key: "tab / shift+tab",
                label: "Focus pane",
            },
            KeyHint {
                key: "arrows / shift+arrows",
                label: "Resize 1 / 5",
            },
            KeyHint {
                key: "b / s / r",
                label: "Toggle views",
            },
            KeyHint {
                key: "m",
                label: "Make main",
            },
            KeyHint {
                key: "f",
                label: "Right / bottom",
            },
            KeyHint {
                key: "enter / esc",
                label: "Done",
            },
        ];
        let ops_layout_mode = [
            KeyHint {
                key: "tab / shift+tab",
                label: "Focus pane",
            },
            KeyHint {
                key: "arrows / shift+arrows",
                label: "Resize 1 / 5",
            },
            KeyHint {
                key: "d",
                label: "Toggle Details",
            },
            KeyHint {
                key: "f",
                label: "Right / bottom",
            },
            KeyHint {
                key: "enter / esc",
                label: "Done",
            },
        ];
        let scrollback_mode = [
            KeyHint {
                key: "↑/↓ / pgup/pgdn",
                label: "Scroll",
            },
            KeyHint {
                key: "home / end",
                label: "Oldest / latest",
            },
            KeyHint {
                key: "esc",
                label: "Return to live input",
            },
        ];
        let items = if app.mode == InteractionMode::Layout && app.active_workspace == Workspace::Dev
        {
            dev_layout_mode.as_slice()
        } else if app.mode == InteractionMode::Layout {
            ops_layout_mode.as_slice()
        } else if app.mode == InteractionMode::TerminalScrollback {
            scrollback_mode.as_slice()
        } else if app.active_workspace == Workspace::Dev {
            if app.focused_terminal_is_running() {
                dev_terminal.as_slice()
            } else {
                dev.as_slice()
            }
        } else if matches!(app.ops.current_route(), OpsRoute::Ssh(_)) {
            ssh.as_slice()
        } else if app.ops.active_destination() == OpsDestination::Deployments {
            match app.ops.current_route() {
                OpsRoute::DeploymentRevision(_) => deployment_revision.as_slice(),
                OpsRoute::DeploymentCompare(_) => deployment_compare.as_slice(),
                _ => deployment_history.as_slice(),
            }
        } else {
            ops.as_slice()
        };
        ShortcutRow {
            items,
            active: false,
            left_glyph: "└",
            fallback: None,
        }
        .render(frame, *row, &theme());
    }
}

fn render_agent_columns(frame: &mut Frame<'_>, app: &TuiApp) {
    let Some(chooser) = app.ops.agents.column_chooser.as_ref() else {
        return;
    };
    let area = adaptive_data_popup_rect(frame.area(), 40, 10);
    let content = OverlayFrame::content_area(area);
    let choice_capacity = content.height.saturating_sub(3).max(1) as usize;
    let overflow = AGENT_COLUMNS.len() > choice_capacity;
    let table_width = content.width.saturating_sub(u16::from(overflow)) as usize;
    let widths = decision_table_widths(table_width, 65);
    let start = chooser
        .selected
        .saturating_sub(choice_capacity.saturating_sub(1));
    let mut lines = chooser.lines(&AGENT_COLUMNS, &widths, start, choice_capacity, &theme());
    lines.push(Line::default());
    let footer = shortcut_line(
        &[
            KeyHint {
                key: "↑/↓",
                label: "Navigate",
            },
            KeyHint {
                key: "space",
                label: "Toggle",
            },
            KeyHint {
                key: "enter",
                label: "Apply",
            },
            KeyHint {
                key: "esc",
                label: "Cancel",
            },
        ],
        &theme(),
        Alignment::Center,
    );
    let lines = overlay_lines_with_footer(lines, footer, content.height);
    OverlayFrame {
        title: Some("Columns"),
    }
    .render(frame, area, lines, &theme());
    if overflow {
        render_overlay_scrollbar(
            frame,
            Rect {
                y: content.y.saturating_add(1),
                height: content.height.saturating_sub(3),
                ..content
            },
            AGENT_COLUMNS.len(),
            chooser.selected,
        );
    }
}

fn render_agent_dataset_filter(frame: &mut Frame<'_>, app: &TuiApp) {
    let Some(filter) = app.ops.agents.dataset_filter.as_ref() else {
        return;
    };
    let area = adaptive_data_popup_rect(frame.area(), 48, 12);
    let content = OverlayFrame::content_area(area);
    let visible_count = content.height.saturating_sub(6).max(1) as usize;
    let filtered_indices = filter.filtered_indices();
    let overflow = filtered_indices.len() > visible_count;
    let table_width = content.width.saturating_sub(u16::from(overflow)) as usize;
    let widths = decision_table_widths(table_width, 50);
    let start = filter
        .selected
        .saturating_sub(visible_count.saturating_sub(1));
    let search = SearchInput {
        query: &filter.query,
        placeholder: "type component or agent type",
    };
    let summary = format!(
        "Server-side filter · {}/{} choices",
        filtered_indices.len(),
        filter.choices.len()
    );
    let mut lines = vec![
        Notice {
            kind: NoticeKind::Info,
            message: &summary,
        }
        .line(&theme()),
        search.line(content.width as usize, &theme()),
        Line::default(),
        DecisionTableRow {
            cells: &["Component", "Agent type"],
            widths: &widths,
            header: true,
            selectable: true,
            selected: false,
        }
        .line(&theme()),
    ];
    if filtered_indices.is_empty() {
        lines.push(
            Notice {
                kind: NoticeKind::Empty,
                message: "No component or agent type matches",
            }
            .line(&theme()),
        );
    } else {
        lines.extend(
            filtered_indices
                .iter()
                .enumerate()
                .skip(start)
                .take(visible_count)
                .filter_map(|(visible_index, choice_index)| {
                    let choice = filter.choices.get(*choice_index)?;
                    let (component, agent_type) = match choice {
                        AgentDatasetScope::All => ("Any", "Any"),
                        AgentDatasetScope::Component(component) => (component.as_str(), "Any"),
                        AgentDatasetScope::AgentType {
                            component,
                            agent_type,
                        } => (component.as_str(), agent_type.as_str()),
                    };
                    Some(
                        DecisionTableRow {
                            cells: &[component, agent_type],
                            widths: &widths,
                            header: false,
                            selectable: true,
                            selected: visible_index == filter.selected,
                        }
                        .line(&theme()),
                    )
                }),
        );
    }
    lines.push(Line::default());
    let footer = shortcut_line(
        &[
            KeyHint {
                key: "type",
                label: "Find",
            },
            KeyHint {
                key: "ctrl+u",
                label: "Clear",
            },
            KeyHint {
                key: "↑/↓",
                label: "Navigate",
            },
            KeyHint {
                key: "enter",
                label: "Apply",
            },
            KeyHint {
                key: "esc",
                label: "Cancel",
            },
        ],
        &theme(),
        Alignment::Center,
    );
    let lines = overlay_lines_with_footer(lines, footer, content.height);
    OverlayFrame {
        title: Some("Agent dataset"),
    }
    .render(frame, area, lines, &theme());
    if overflow {
        render_overlay_scrollbar(
            frame,
            Rect {
                y: content.y.saturating_add(4),
                height: content.height.saturating_sub(6),
                ..content
            },
            filtered_indices.len(),
            filter.selected,
        );
    }
    if content.width > 0 && content.height > 1 {
        frame.set_cursor_position(Position::new(
            content
                .x
                .saturating_add(search.cursor_column(content.width as usize) as u16),
            content.y.saturating_add(1),
        ));
    }
}

fn decision_table_widths(total_width: usize, first_percent: usize) -> [usize; 2] {
    let available = total_width.saturating_sub(3);
    let first = available.saturating_mul(first_percent) / 100;
    [first, available.saturating_sub(first)]
}

fn render_dev_workspace(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    frame.render_widget(Paragraph::new("").style(surface_style()), area);
    let chrome = PaneChrome { area };
    let input = LayoutInput {
        area,
        active_workspace: app.active_workspace,
        dev_primary: app.dev_primary,
        focused_dev_view: app.dev_focus,
        mode: app.mode.current(),
        context_picker_rows: context_picker_layout_rows(&app.context_switcher),
        context_picker_selected: app.context_switcher.selected,
        context_picker_prefix_height: context_picker_prefix_height(&app.context_switcher),
        ops_details_visible: false,
        ops_layout_id: app.ops_layout_id(),
        dev_session_status_widths: [0, 0],
        layout: app.layout.clone(),
    };

    if let Some((primary, secondary)) = layout::dev_split_regions(area, &input) {
        let mut dividers = vec![primary];
        if let Some(secondary) = secondary {
            dividers.push(secondary);
        }
        chrome.render_dividers(frame, &dividers, &theme());
    }

    for (panel, panel_area) in layout::dev_view_areas(area, &input) {
        if panel_area.width == 0 || panel_area.height == 0 {
            continue;
        }
        let body = chrome.body_area(panel_area);
        let content = chrome.content_area(body);
        match panel {
            DevView::Repl => render_repl_view(frame, content, app),
            DevView::BuildDeploy => render_output_view(frame, content, app),
            DevView::Server => render_server_view(frame, content, app),
        }
        chrome.render_header(
            frame,
            panel_area,
            panel.label(),
            if panel == app.dev_focus {
                PaneFocus::Active
            } else {
                PaneFocus::Idle
            },
            &theme(),
        );
        chrome.render_body_boundary(frame, body, &theme());
    }
}

fn render_repl_view(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    frame.render_widget(Paragraph::new("").style(surface_style()), area);
    let [summary_area, terminal_area] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .areas(area);

    frame.render_widget(
        Paragraph::new(repl_status_line(
            &app.repl,
            terminal_input_label(app, NestedCliTarget::Repl),
        ))
        .style(surface_style()),
        summary_area,
    );

    let terminal_content = terminal_content_area(terminal_area);
    let lines = if app.repl.run.status == ReplStatus::Stopped && app.repl.run.exit_code.is_none() {
        vec![prefixed_line(
            "Open Commands with ctrl+x a to start `golem repl`.",
        )]
    } else {
        repl_screen_lines(&app.repl.run, terminal_content.height as usize)
    };

    frame.render_widget(
        Paragraph::new(lines).style(surface_style()),
        terminal_content,
    );
    if let Some(slot) = render_output_scrollbar(frame, terminal_area, &app.repl.run.screen) {
        app.geometry.add_region(
            RegionKind::Scrollbar(ScrollbarTarget::Dev(DevView::Repl)),
            slot.area,
        );
    }

    render_terminal_cursor(
        frame,
        terminal_content,
        &app.repl.run.screen,
        app.terminal_input_owns(NestedCliTarget::Repl),
    );
}

fn render_server_view(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    frame.render_widget(Paragraph::new("").style(surface_style()), area);
    let [summary_area, output_area] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .areas(area);

    frame.render_widget(
        Paragraph::new(server_status_line(
            &app.server,
            terminal_input_label(app, NestedCliTarget::Server),
        ))
        .style(surface_style()),
        summary_area,
    );

    let output_lines = if app.server.run.terminal.is_empty() {
        if app.server.available {
            vec![prefixed_line(
                "Server logs will appear here. Use ctrl+x a to start.",
            )]
        } else {
            vec![prefixed_line("Local server is unavailable.")]
        }
    } else {
        render_output_lines(&app.server.run.terminal, output_area.height as usize)
    };
    let output_content = terminal_content_area(output_area);
    frame.render_widget(
        Paragraph::new(output_lines)
            .style(surface_style())
            .wrap(Wrap { trim: false }),
        output_content,
    );
    if let Some(slot) = render_output_scrollbar(frame, output_area, &app.server.run.terminal) {
        app.geometry.add_region(
            RegionKind::Scrollbar(ScrollbarTarget::Dev(DevView::Server)),
            slot.area,
        );
    }
    render_terminal_cursor(
        frame,
        output_content,
        &app.server.run.terminal,
        app.terminal_input_owns(NestedCliTarget::Server),
    );
}

fn surface_style() -> Style {
    Style::default().fg(theme().text).bg(theme().surface)
}

fn prefixed_line(text: impl Into<String>) -> Line<'static> {
    Line::from(text.into())
}

fn render_help(frame: &mut Frame<'_>, app: &TuiApp) {
    let area = adaptive_data_popup_rect(frame.area(), 48, 12);
    let content = OverlayFrame {
        title: Some("Help"),
    }
    .render_shell(frame, area, &theme());
    if content.height == 0 {
        return;
    }
    let footer_height = content.height.min(1);
    let body = Rect {
        height: content.height.saturating_sub(footer_height),
        ..content
    };
    let footer = Rect {
        y: body.bottom(),
        height: footer_height,
        ..content
    };
    let mut lines = help_lines(app, body.width as usize);
    let overflow = lines.len() > body.height as usize;
    if overflow {
        lines = help_lines(app, body.width.saturating_sub(1) as usize);
    }
    app.help_content_height.set(lines.len());
    app.help_viewport_height.set(body.height as usize);
    let offset = app
        .help_scroll
        .min(lines.len().saturating_sub(body.height as usize));
    frame.render_widget(
        Paragraph::new(lines)
            .style(
                Style::default()
                    .fg(theme().text)
                    .bg(theme().overlay_background),
            )
            .scroll((offset.min(u16::MAX as usize) as u16, 0)),
        Rect {
            width: body.width.saturating_sub(u16::from(overflow)),
            ..body
        },
    );
    if footer.height > 0 {
        frame.render_widget(
            Paragraph::new(shortcut_line(
                &[
                    KeyHint {
                        key: "↑/↓ / pgup/pgdn",
                        label: "Scroll",
                    },
                    KeyHint {
                        key: "esc",
                        label: "Close",
                    },
                ],
                &theme(),
                Alignment::Center,
            ))
            .style(Style::default().bg(theme().overlay_background)),
            footer,
        );
    }
    render_overlay_scrollbar(frame, body, app.help_content_height.get(), offset);
    if overflow {
        app.geometry.add_region(
            RegionKind::Scrollbar(ScrollbarTarget::Help),
            Rect {
                x: body.right().saturating_sub(1),
                width: 1,
                ..body
            },
        );
    }
}

fn help_lines(app: &TuiApp, width: usize) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(Span::styled(
            fit("Keyboard Shortcuts", width),
            Style::default().add_modifier(Modifier::BOLD),
        ))
        .alignment(Alignment::Left),
        Line::default(),
    ];

    push_action_section_for_app(
        &mut lines,
        app,
        width,
        "Global",
        &[
            ActionId::OpenPalette,
            ActionId::OpenContextPicker,
            ActionId::ShowHelp,
            ActionId::Quit,
        ],
    );
    push_section_break(&mut lines, width, "Leader");
    push_raw_help(&mut lines, width, "ctrl+x w", "Workspaces");
    push_raw_help(&mut lines, width, "ctrl+x v", "Views");
    push_raw_help(&mut lines, width, "ctrl+x l", "Layout mode");
    push_raw_help(&mut lines, width, "ctrl+x a", "Commands · Context");
    push_raw_help(&mut lines, width, "ctrl+x j", "Jobs");
    push_raw_help(&mut lines, width, "ctrl+x e", "Context");

    push_section_break(&mut lines, width, "Palette");
    push_raw_help(&mut lines, width, "type", "Filter commands");
    push_raw_help(&mut lines, width, "up / down", "Move selection");
    push_raw_help(&mut lines, width, "left / right", "Switch All / Context");
    push_raw_help(&mut lines, width, "enter", "Execute selected action");
    push_raw_help(&mut lines, width, "esc / ctrl+c", "Close palette");

    if app.active_workspace == Workspace::Dev {
        push_section_break(&mut lines, width, "Dev panes");
        push_raw_help(&mut lines, width, "tab / shift+tab", "Focus visible pane");
        push_raw_help(
            &mut lines,
            width,
            "ctrl+x l",
            "Resize, place, show, hide, or promote panes",
        );
        push_raw_help(&mut lines, width, "pageup", "Enter terminal scrollback");
        push_raw_help(&mut lines, width, "mouse wheel", "Scroll terminal history");
        push_raw_help(&mut lines, width, "ctrl+x", "Return CLI input to the TUI");
        push_raw_help(
            &mut lines,
            width,
            "enter / click",
            "Give a running pane input to the CLI",
        );
        push_raw_help(
            &mut lines,
            width,
            "esc",
            "Return from scrollback to the prior input owner",
        );
    } else if matches!(app.ops.current_route(), OpsRoute::Ssh(_)) {
        push_section_break(&mut lines, width, "Agent SSH");
        push_raw_help(
            &mut lines,
            width,
            "enter",
            "Run complete input or continue a multiline command",
        );
        push_raw_help(&mut lines, width, "ctrl+enter", "Run the current input now");
        push_raw_help(
            &mut lines,
            width,
            "tab",
            "Fetch and apply completion choices",
        );
        push_raw_help(
            &mut lines,
            width,
            "up / down",
            "Select completion or command history",
        );
        push_raw_help(&mut lines, width, "alt+left / alt+right", "Move by word");
        push_raw_help(&mut lines, width, "ctrl+w", "Delete the previous word");
        push_raw_help(&mut lines, width, "ctrl+a / ctrl+e", "Start / end of line");
        push_raw_help(
            &mut lines,
            width,
            "ctrl+u / ctrl+k",
            "Delete to start / end of line",
        );
        push_raw_help(&mut lines, width, "ctrl+c", "Cancel the running command");
        push_raw_help(&mut lines, width, "ctrl+x", "Return control to the TUI");
        lines.push(Line::default());
        lines.push(
            Notice {
                kind: NoticeKind::Warning,
                message: "Tab completion runs bounded helper commands on the Agent; those calls are durable and appear in its oplog",
            }
            .line(&theme()),
        );
    } else if app.ops.active_destination() == OpsDestination::Overview {
        push_section_break(&mut lines, width, "Overview");
        if matches!(app.ops.current_route(), OpsRoute::OverviewIssues) {
            push_raw_help(&mut lines, width, "up / down", "Select an issue");
            push_raw_help(
                &mut lines,
                width,
                "enter / click",
                "Open owning destination",
            );
            push_raw_help(&mut lines, width, "esc", "Return to Overview");
        } else {
            push_raw_help(&mut lines, width, "up / down", "Select a destination");
            push_raw_help(&mut lines, width, "enter / click", "Open destination");
            push_raw_help(&mut lines, width, "ctrl+r", "Refresh Overview status");
        }
    } else if app.ops.active_destination() == OpsDestination::Oplog {
        push_section_break(&mut lines, width, "Oplog");
        push_raw_help(
            &mut lines,
            width,
            "left / right",
            "Grouped or exact Entries",
        );
        push_raw_help(
            &mut lines,
            width,
            "tab / shift+tab",
            "Focus journal or details",
        );
        push_raw_help(&mut lines, width, "up / down", "Select or scroll details");
        push_raw_help(&mut lines, width, "pageup / pagedown", "Move by page");
        push_raw_help(
            &mut lines,
            width,
            "type / backspace",
            "Edit the selected Loaded filter or Server search",
        );
        push_raw_help(&mut lines, width, "ctrl+f", "Filter entries already loaded");
        push_raw_help(&mut lines, width, "ctrl+s", "Edit server-side search");
        push_raw_help(&mut lines, width, "enter", "Run selected server search");
        push_raw_help(
            &mut lines,
            width,
            "ctrl+enter",
            "Load contiguous context around the selected entry",
        );
        push_raw_help(&mut lines, width, "ctrl+n", "Load the next bounded batch");
        push_raw_help(&mut lines, width, "ctrl+g", "Stop the active search");
        push_raw_help(&mut lines, width, "ctrl+o", "Toggle newest / oldest order");
        push_raw_help(&mut lines, width, "ctrl+r", "Restart the bounded query");
        push_raw_help(&mut lines, width, "ctrl+x l", "Resize or hide details");
        push_raw_help(&mut lines, width, "ctrl+x v o", "Open Overview");
    } else if app.ops.active_destination() == OpsDestination::Stream {
        push_action_section_for_app(
            &mut lines,
            app,
            width,
            "Agent Stream",
            &[ActionId::ToggleAgentStream],
        );
        push_raw_help(&mut lines, width, "up / down", "Scroll buffered events");
        push_raw_help(&mut lines, width, "pageup / pagedown", "Scroll by page");
        push_raw_help(&mut lines, width, "home", "Show oldest buffered events");
        push_raw_help(&mut lines, width, "end", "Follow latest events");
        push_raw_help(&mut lines, width, "ctrl+x v a", "Select an exact Agent");
    } else if app.ops.active_destination() == OpsDestination::Metrics {
        push_section_break(&mut lines, width, "Metrics");
        if matches!(app.ops.current_route(), OpsRoute::MetricsPanel(_)) {
            push_raw_help(
                &mut lines,
                width,
                "shift+left / shift+right",
                "Inspect chart samples",
            );
            push_raw_help(&mut lines, width, "click / wheel", "Inspect chart sample");
            push_raw_help(
                &mut lines,
                width,
                "enter",
                "Open exact sample or aggregate bucket in Oplog",
            );
            push_raw_help(&mut lines, width, "esc", "Return to dashboard");
        } else {
            push_raw_help(&mut lines, width, "left / right", "Dashboard or Explore");
            if app.ops.metrics.mode == MetricsMode::Dashboard {
                push_raw_help(
                    &mut lines,
                    width,
                    "up / down / wheel",
                    "Select dashboard panel",
                );
                push_raw_help(&mut lines, width, "enter / click", "Expand selected panel");
            } else {
                push_raw_help(
                    &mut lines,
                    width,
                    "tab / shift+tab",
                    "Focus family, series, or chart",
                );
                push_raw_help(
                    &mut lines,
                    width,
                    "up / down",
                    "Select; at the end load the next page",
                );
                push_raw_help(
                    &mut lines,
                    width,
                    "ctrl+space",
                    "Show or hide selected series (maximum six)",
                );
                push_raw_help(
                    &mut lines,
                    width,
                    "shift+left / shift+right",
                    "Inspect focused chart",
                );
                push_raw_help(
                    &mut lines,
                    width,
                    "enter",
                    "Open exact sample or aggregate bucket in Oplog",
                );
            }
        }
        push_raw_help(&mut lines, width, "ctrl+s", "Switch Agents / Server source");
        push_raw_help(
            &mut lines,
            width,
            "ctrl+t",
            "Choose preset or absolute time range",
        );
        push_raw_help(&mut lines, width, "ctrl+l", "Toggle Live / Paused");
        push_raw_help(&mut lines, width, "ctrl+r", "Refresh now");
        push_raw_help(&mut lines, width, "ctrl+x v o", "Open Overview");
    } else if app.ops.active_destination() == OpsDestination::Configuration {
        push_section_break(&mut lines, width, "Configuration");
        push_raw_help(
            &mut lines,
            width,
            "left / right",
            "Environment, Account, or Server",
        );
        push_raw_help(
            &mut lines,
            width,
            "tab / shift+tab",
            "Focus kinds, items, or details",
        );
        push_raw_help(&mut lines, width, "up / down", "Select or scroll details");
        push_raw_help(&mut lines, width, "ctrl+r", "Reload selected kind");
        push_raw_help(&mut lines, width, "ctrl+x v o", "Open Overview");
    } else if app.ops_agents_focused() {
        push_action_section_for_app(
            &mut lines,
            app,
            width,
            "Agents Overview",
            &[
                ActionId::RefreshAgents,
                ActionId::OpenAgentDatasetFilter,
                ActionId::IncludeAgentMatches,
                ActionId::ExcludeAgentMatches,
                ActionId::LoadMoreAgents,
                ActionId::ToggleAgentAutoRefresh,
                ActionId::ToggleAgentDetails,
                ActionId::CycleAgentMode,
                ActionId::ToggleAgentStream,
                ActionId::OpenAgentScopeInOplog,
                ActionId::OpenAgentScopeInMetrics,
            ],
        );
        push_raw_help(&mut lines, width, "type", "Find within loaded agents");
        push_raw_help(&mut lines, width, "ctrl+x f", "Change local find field");
        push_raw_help(
            &mut lines,
            width,
            "tab / shift+tab",
            "Focus list or details",
        );
        push_raw_help(
            &mut lines,
            width,
            "up / down",
            "Move or scroll focused pane",
        );
        push_raw_help(&mut lines, width, "pageup / pagedown", "Move by page");
        push_raw_help(&mut lines, width, "home / end", "Move to first / last row");
        push_raw_help(&mut lines, width, "left / right", "Pan visible columns");
        push_raw_help(
            &mut lines,
            width,
            "ctrl+space",
            "Include or exclude focused agent",
        );
        push_raw_help(&mut lines, width, "enter", "Open selected Agent");
        push_raw_help(
            &mut lines,
            width,
            "ctrl+x a",
            "Columns and collection actions",
        );
        push_raw_help(&mut lines, width, "ctrl+x l", "Resize or hide details");
    } else if app.ops_document_focused() {
        push_action_section_for_app(
            &mut lines,
            app,
            width,
            "Agent",
            &[
                ActionId::ToggleAgentStream,
                ActionId::OpenAgentScopeInOplog,
                ActionId::OpenAgentScopeInMetrics,
            ],
        );
        push_raw_help(&mut lines, width, "up / down", "Scroll Agent details");
        push_raw_help(&mut lines, width, "esc", "Return to Agents");
    } else {
        push_section_break(&mut lines, width, "Ops subject");
        push_raw_help(&mut lines, width, "up / down", "Scroll Overview");
        push_raw_help(&mut lines, width, "pageup / pagedown", "Scroll by page");
        push_raw_help(&mut lines, width, "home / end", "First / last line");
        push_raw_help(&mut lines, width, "esc", "Return to parent subject");
        push_raw_help(&mut lines, width, "ctrl+r", "Refresh typed provider data");
    }

    lines.push(Line::default());
    lines.push(Line::from(fit("Press esc to close this help.", width)).alignment(Alignment::Left));
    lines
}

fn push_action_section_for_app(
    lines: &mut Vec<Line<'static>>,
    app: &TuiApp,
    width: usize,
    title: &'static str,
    ids: &[ActionId],
) {
    push_section_break(lines, width, title);
    for id in ids {
        push_action_help_for_app(lines, app, action(*id), width);
    }
}

fn push_section_break(lines: &mut Vec<Line<'static>>, width: usize, title: &'static str) {
    if lines.last().is_some_and(|line| !line.spans.is_empty()) {
        lines.push(Line::default());
    }
    lines.push(
        Line::from(Span::styled(
            fit(title, width),
            Style::default()
                .fg(theme().text)
                .add_modifier(Modifier::BOLD),
        ))
        .alignment(Alignment::Left),
    );
}

fn push_action_help_for_app(
    lines: &mut Vec<Line<'static>>,
    app: &TuiApp,
    action: &ActionDefinition,
    width: usize,
) {
    let shortcut = action.shortcut.unwrap_or("-");
    let suffix = match app.action_availability(action) {
        ActionAvailability::Available => String::new(),
        ActionAvailability::Unavailable(reason) => format!(" ({reason})"),
    };
    let label = format!("{}{suffix}", action.label);
    lines.push(
        HelpRow {
            key: shortcut,
            label: &label,
        }
        .line(width, &theme()),
    );
}

fn push_raw_help(
    lines: &mut Vec<Line<'static>>,
    width: usize,
    shortcut: &'static str,
    label: &'static str,
) {
    lines.push(
        HelpRow {
            key: shortcut,
            label,
        }
        .line(width, &theme()),
    );
}

fn leader_key_hints(app: &TuiApp) -> Vec<KeyHint<'static>> {
    let entries: &[(&str, &str)] = match app.leader.group {
        None => &[
            ("w", "Workspaces"),
            ("v", "Views"),
            ("l", "Layout"),
            ("a", "Commands"),
            ("j", "Jobs"),
            ("e", "Context"),
        ],
        Some(LeaderGroup::Workspaces) => {
            &[("n", "Next"), ("p", "Previous"), ("d", "Dev"), ("o", "Ops")]
        }
        Some(LeaderGroup::Views) if app.active_workspace == Workspace::Dev => {
            &[("b", "Build & Deploy"), ("s", "Server"), ("r", "REPL")]
        }
        Some(LeaderGroup::Views) => &[
            ("o", "Overview"),
            ("a", "Agents"),
            ("l", "Oplog"),
            ("s", "Stream"),
            ("m", "Metrics"),
            ("d", "Deployments"),
            ("c", "Configuration"),
            ("n/p", "Next/Previous"),
        ],
    };
    entries
        .iter()
        .map(|(key, label)| KeyHint { key, label })
        .collect()
}

fn render_output_view(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    frame.render_widget(Paragraph::new("").style(surface_style()), area);
    let [summary_area, output_area] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .areas(area);

    let run = app.command_run.as_ref();
    let summary = match run {
        Some(run) => command_status_line(run, terminal_input_label(app, NestedCliTarget::Command)),
        None => status_summary_line(
            StatusKind::Idle,
            "idle".to_string(),
            &[
                ("job", "none".to_string()),
                ("yes", flag_state(app.command_options.yes).to_string()),
                ("reset", flag_state(app.command_options.reset).to_string()),
                ("actions", "ctrl+x a".to_string()),
            ],
        ),
    };
    frame.render_widget(Paragraph::new(summary).style(surface_style()), summary_area);

    let output_lines = run
        .map(|run| render_output_lines(&run.terminal, output_area.height as usize))
        .unwrap_or_else(|| vec![prefixed_line("Output will appear here.")]);
    let output_content = run
        .map(|_| terminal_content_area(output_area))
        .unwrap_or_else(|| terminal_content_area(output_area));
    frame.render_widget(
        Paragraph::new(output_lines)
            .style(surface_style())
            .wrap(Wrap { trim: false }),
        output_content,
    );
    if let Some(run) = run {
        if let Some(slot) = render_output_scrollbar(frame, output_area, &run.terminal) {
            app.geometry.add_region(
                RegionKind::Scrollbar(ScrollbarTarget::Dev(DevView::BuildDeploy)),
                slot.area,
            );
        }
        render_terminal_cursor(
            frame,
            output_content,
            &run.terminal,
            app.terminal_input_owns(NestedCliTarget::Command),
        );
    }
}

fn render_output_scrollbar(
    frame: &mut Frame<'_>,
    area: Rect,
    output: &TerminalScreen,
) -> Option<PaneScrollbarSlot> {
    let visible_height = area.height as usize;
    let total = output.total_lines();
    if output.max_scrollback() == 0 || area.width == 0 || visible_height == 0 {
        return None;
    }

    let position = output_scrollbar_position(total, visible_height, output.scrollback());
    let mut state = ScrollbarState::new(total)
        .position(position)
        .viewport_content_length(visible_height);

    let slot = PaneScrollbarSlot {
        area: Rect::new(area.right().saturating_sub(1), area.y, 1, area.height),
    };
    render_scrollbar(frame, slot, &mut state, &theme());
    Some(slot)
}

fn terminal_content_area(area: Rect) -> Rect {
    Rect {
        width: area
            .width
            .saturating_sub(u16::from(area.width > 0 && area.height > 0)),
        ..area
    }
}

fn render_terminal_cursor(
    frame: &mut Frame<'_>,
    area: Rect,
    screen: &TerminalScreen,
    active: bool,
) {
    if active
        && let Some(cursor) = screen.cursor_position(Position::new(area.x, area.y))
        && cursor.x < area.right()
        && cursor.y < area.bottom()
    {
        frame.set_cursor_position(cursor);
    }
}

pub(super) fn output_scrollbar_position(
    total: usize,
    visible_height: usize,
    scroll_offset: usize,
) -> usize {
    let max_top_line = total.saturating_sub(visible_height);
    if max_top_line == 0 {
        return 0;
    }

    let offset = scroll_offset.min(max_top_line);
    let end = total.saturating_sub(offset);
    let top_line = end.saturating_sub(visible_height);

    top_line.saturating_mul(total.saturating_sub(1)) / max_top_line
}

pub(super) fn scrollbar_value_from_pointer(area: Rect, y: u16, maximum: usize) -> usize {
    if maximum == 0 || area.height <= 1 {
        return 0;
    }
    let start = area.y.saturating_add(u16::from(area.height > 2));
    let end = area.bottom().saturating_sub(1 + u16::from(area.height > 2));
    if y <= start {
        return 0;
    }
    if y >= end {
        return maximum;
    }
    let length = end.saturating_sub(start) as usize;
    usize::from(y.saturating_sub(start)).saturating_mul(maximum) / length.max(1)
}

fn command_status_line(run: &CommandRun, input: &'static str) -> Line<'static> {
    status_summary_line(
        command_status_kind(run.status),
        command_status_display(run),
        &[
            ("input", input.to_string()),
            ("job", run.kind.title().to_string()),
            ("yes", flag_state(run.options.yes).to_string()),
            ("reset", flag_state(run.options.reset).to_string()),
            ("command", command_display(&run.args)),
            ("context", run.launch_context.clone()),
        ],
    )
}

fn server_status_line(server: &LocalServerService, input: &'static str) -> Line<'static> {
    let run = &server.run;
    let clean = run.clean;
    let ports = run.bound_ports.as_ref().map_or_else(
        || {
            if run.ports_file.is_some() {
                "ports: awaiting file".to_string()
            } else {
                "ports: not observed".to_string()
            }
        },
        |ports| {
            format!(
                "ports: {}/{}/{}",
                ports.router_port, ports.custom_request_port, ports.mcp_port
            )
        },
    );
    status_summary_line(
        server_status_kind(run.status),
        server_status_display(run),
        &[
            ("input", input.to_string()),
            ("session", "server".to_string()),
            ("clean", flag_state(clean).to_string()),
            ("ports", ports.trim_start_matches("ports: ").to_string()),
            ("command", command_display(&run.args)),
            ("context", run.launch_context.clone()),
        ],
    )
}

fn repl_status_line(repl: &ReplState, input: &'static str) -> Line<'static> {
    let run = &repl.run;
    status_summary_line(
        repl_status_kind(run.status),
        run.status.title().to_string(),
        &[
            ("input", input.to_string()),
            ("session", "repl".to_string()),
            ("command", command_display(&run.args)),
            ("context", run.launch_context.clone()),
        ],
    )
}

pub(super) fn repl_status_kind(status: ReplStatus) -> StatusKind {
    match status {
        ReplStatus::Starting | ReplStatus::Running | ReplStatus::Stopping => StatusKind::Running,
        ReplStatus::Stopped => StatusKind::Idle,
        ReplStatus::Failed => StatusKind::Failed,
    }
}

fn terminal_input_label(app: &TuiApp, target: NestedCliTarget) -> &'static str {
    if app.mode == InteractionMode::TerminalScrollback && app.dev_focus == target_dev_view(target) {
        "TUI · scrollback"
    } else if app.terminal_input_owns(target) {
        "CLI"
    } else if app.focused_nested_cli_target() == Some(target) {
        "TUI · enter → CLI"
    } else {
        "TUI"
    }
}

fn target_dev_view(target: NestedCliTarget) -> DevView {
    match target {
        NestedCliTarget::Command => DevView::BuildDeploy,
        NestedCliTarget::Server => DevView::Server,
        NestedCliTarget::Repl => DevView::Repl,
    }
}

fn server_status_display(run: &ServerRun) -> String {
    if run.is_running() {
        format!(
            "{} {}",
            spinner_symbol(run.spinner_frame),
            run.status.title()
        )
    } else {
        run.status.title().to_string()
    }
}

pub(super) fn server_status_kind(status: ServerStatus) -> StatusKind {
    match status {
        ServerStatus::Starting | ServerStatus::Running | ServerStatus::Stopping => {
            StatusKind::Running
        }
        ServerStatus::Stopped => StatusKind::Idle,
        ServerStatus::Failed => StatusKind::Failed,
    }
}

pub(super) fn command_status_kind(status: CommandStatus) -> StatusKind {
    match status {
        CommandStatus::Running | CommandStatus::Cancelling | CommandStatus::Succeeded => {
            StatusKind::Running
        }
        CommandStatus::Failed | CommandStatus::Killed => StatusKind::Failed,
    }
}

fn status_summary_line(
    kind: StatusKind,
    status: String,
    fields: &[(&'static str, String)],
) -> Line<'static> {
    let mut spans = StatusMarker {
        kind,
        label: &status,
    }
    .spans(&theme())
    .to_vec();
    for (label, value) in fields {
        spans.push(Span::styled(
            " · ",
            Style::default().fg(theme().border_subtle),
        ));
        spans.push(Span::styled(
            format!("{label} "),
            Style::default().fg(theme().text_muted),
        ));
        spans.push(Span::styled(
            value.clone(),
            Style::default().fg(theme().text_secondary),
        ));
    }
    Line::from(spans)
}

fn command_status_display(run: &CommandRun) -> String {
    if matches!(
        run.status,
        CommandStatus::Running | CommandStatus::Cancelling
    ) {
        format!(
            "{} {}",
            spinner_symbol(run.spinner_frame),
            run.status.title()
        )
    } else {
        run.status.title().to_string()
    }
}

fn spinner_symbol(frame: usize) -> &'static str {
    const FRAMES: [&str; 4] = ["-", "\\", "|", "/"];
    FRAMES[frame % FRAMES.len()]
}

fn flag_state(enabled: bool) -> &'static str {
    if enabled { "on" } else { "off" }
}

fn render_output_lines(buffer: &TerminalScreen, height: usize) -> Vec<Line<'static>> {
    buffer
        .lines()
        .into_iter()
        .take(height)
        .map(output_line)
        .collect()
}

fn repl_screen_lines(run: &ReplRun, height: usize) -> Vec<Line<'static>> {
    let mut lines = run
        .screen
        .lines()
        .into_iter()
        .take(height)
        .map(output_line)
        .collect::<Vec<_>>();

    if let Some(error) = &run.last_error
        && !lines.is_empty()
    {
        lines[0] = Line::from(Span::styled(
            error.clone(),
            Style::default().fg(theme().error),
        ));
    }

    lines
}

pub(super) fn repl_screen_size_for_terminal(cols: u16, rows: u16) -> (u16, u16) {
    let screen_rows = rows.saturating_sub(5).max(1);
    let screen_cols = cols.saturating_sub(2).max(1);
    (screen_rows, screen_cols)
}

pub(super) fn pty_size_for_region(area: Rect) -> (u16, u16) {
    (
        area.width.saturating_sub(2).max(1),
        area.height.saturating_sub(1).max(1),
    )
}

fn output_line(line: Line<'static>) -> Line<'static> {
    Line::from(
        line.spans
            .into_iter()
            .map(span_with_surface_bg)
            .collect::<Vec<_>>(),
    )
}

fn span_with_surface_bg(mut span: Span<'static>) -> Span<'static> {
    span.style = span.style.bg(theme().surface);
    span
}

fn render_context_picker(frame: &mut Frame<'_>, app: &TuiApp) {
    let selected = app
        .context_switcher
        .selected
        .min(app.context_switcher.row_count().saturating_sub(1));
    let rows = context_picker_rows(&app.context_switcher);
    let area = adaptive_data_popup_rect(frame.area(), 48, 10);
    let content = OverlayFrame::content_area(area);
    let (title, subtitle) = match app.context_switcher.mode {
        ContextPickerStep::Targets => (
            "Switch Context",
            format!("Current: {}", app.selected_target.context.short_label()),
        ),
        ContextPickerStep::AppEnvironments => (
            "Select App Environment",
            app.context_switcher
                .selected_server_key
                .as_ref()
                .and_then(|server_key| {
                    app.context_switcher
                        .targets
                        .iter()
                        .find(|target| &target.key == server_key)
                })
                .map(|target| format!("Server: {} - {}", target.label, target.detail))
                .unwrap_or_else(|| "Server app environments".to_string()),
        ),
    };
    let mut lines = vec![
        Notice {
            kind: NoticeKind::Info,
            message: &subtitle,
        }
        .line(&theme()),
        Line::default(),
    ];

    if app.context_switcher.switch_running {
        lines.push(
            Notice {
                kind: NoticeKind::Loading,
                message: "Switching context",
            }
            .line(&theme()),
        );
        lines.push(Line::default());
    }
    if let Some(error) = &app.context_switcher.last_error {
        lines.push(
            Notice {
                kind: NoticeKind::Error,
                message: error,
            }
            .line(&theme()),
        );
        lines.push(Line::default());
    }

    let prefix_height = context_picker_prefix_height(&app.context_switcher);
    debug_assert_eq!(prefix_height, lines.len());
    let row_capacity = (content.height as usize)
        .saturating_sub(prefix_height)
        .saturating_sub(2)
        .max(1);
    let selected_line = rows
        .iter()
        .position(|row| {
            matches!(
                row,
                ContextPickerRenderRow::Item {
                    selectable_index,
                    ..
                } if *selectable_index == selected
            )
        })
        .unwrap_or_default();
    let mut start = selected_line.saturating_sub(row_capacity.saturating_sub(1));
    if start > 0
        && matches!(
            rows.get(start.saturating_sub(1)),
            Some(ContextPickerRenderRow::Section(_))
        )
        && selected_line.saturating_sub(start).saturating_add(2) <= row_capacity
    {
        start = start.saturating_sub(1);
    }
    let overflow = rows.len() > row_capacity;
    let label_width = context_picker_label_width(&rows);
    let content_width = content.width.saturating_sub(u16::from(overflow)) as usize;
    lines.extend(
        rows.iter()
            .skip(start)
            .take(row_capacity)
            .map(|row| context_picker_render_line(row, selected, label_width, content_width)),
    );

    lines.push(Line::default());
    let footer_items = match app.context_switcher.mode {
        ContextPickerStep::Targets => [
            KeyHint {
                key: "enter",
                label: "Select",
            },
            KeyHint {
                key: "↑/↓",
                label: "Navigate",
            },
            KeyHint {
                key: "esc",
                label: "Close",
            },
        ],
        ContextPickerStep::AppEnvironments => [
            KeyHint {
                key: "enter",
                label: "Switch",
            },
            KeyHint {
                key: "↑/↓",
                label: "Navigate",
            },
            KeyHint {
                key: "esc",
                label: "Servers",
            },
        ],
    };
    let footer = shortcut_line(&footer_items, &theme(), Alignment::Center);
    let lines = overlay_lines_with_footer(lines, footer, content.height);

    OverlayFrame { title: Some(title) }.render(frame, area, lines, &theme());
    if overflow {
        render_overlay_scrollbar(
            frame,
            Rect {
                y: content.y.saturating_add(prefix_height as u16),
                height: row_capacity.min(u16::MAX as usize) as u16,
                ..content
            },
            rows.len(),
            selected_line,
        );
    }
    if app.context_switcher.environment_list_running {
        render_context_environment_loading(frame, app);
    }
}

fn render_context_switch_confirm(frame: &mut Frame<'_>, app: &TuiApp) {
    let area = centered_rect_fixed(72, 11, frame.area());
    let message = app
        .context_switch_dev_blocker_message()
        .unwrap_or_else(|| "Switching context will stop context-bound work.".to_string());
    let (status_kind, status) = if app.context_switcher.waiting_for_dev_stop {
        (
            NoticeKind::Loading,
            "Waiting for work to stop; enter again after five seconds to force stop.",
        )
    } else {
        (
            NoticeKind::Info,
            "Press enter to stop them gracefully, or esc to keep the current context.",
        )
    };
    let lines = vec![
        Notice {
            kind: NoticeKind::Warning,
            message: &message,
        }
        .popup_line(&theme()),
        Line::default(),
        Notice {
            kind: status_kind,
            message: status,
        }
        .line(&theme()),
        Line::default(),
        shortcut_line(
            &[
                KeyHint {
                    key: "enter",
                    label: if app.context_switcher.waiting_for_dev_stop {
                        "Force stop when ready"
                    } else {
                        "Confirm"
                    },
                },
                KeyHint {
                    key: "esc",
                    label: "Cancel",
                },
            ],
            &theme(),
            Alignment::Center,
        ),
    ];
    OverlayFrame {
        title: Some("Switch context?"),
    }
    .render(frame, area, lines, &theme());
}

fn render_context_environment_loading(frame: &mut Frame<'_>, app: &TuiApp) {
    let area = centered_rect_fixed(52, 9, frame.area());
    let spinner = spinner_symbol(app.context_switcher.environment_list_spinner_frame);
    let message = format!("{spinner} Loading app environments");
    let lines = vec![
        Notice {
            kind: NoticeKind::Loading,
            message: &message,
        }
        .line(&theme()),
        Line::default(),
        shortcut_line(
            &[
                KeyHint {
                    key: "esc",
                    label: "Cancel",
                },
                KeyHint {
                    key: "ctrl+q",
                    label: "Quit",
                },
            ],
            &theme(),
            Alignment::Center,
        ),
    ];
    OverlayFrame {
        title: Some("Loading"),
    }
    .render(frame, area, lines, &theme());
}

#[derive(Debug, Clone)]
pub(super) enum ContextPickerRenderRow {
    Section(String),
    Item {
        selectable_index: usize,
        label: String,
        marker: Option<String>,
        detail: String,
        unavailable: bool,
    },
}

pub(super) fn context_picker_rows(
    context_switcher: &ContextSwitcherState,
) -> Vec<ContextPickerRenderRow> {
    match context_switcher.mode {
        ContextPickerStep::Targets => {
            context_switcher
                .targets
                .iter()
                .enumerate()
                .fold(
                    (Vec::new(), None),
                    |(mut rows, previous_group), (index, target)| {
                        let group = context_target_group(target);
                        if previous_group != Some(group) {
                            rows.push(ContextPickerRenderRow::Section(group.label().to_string()));
                        }
                        rows.push(ContextPickerRenderRow::Item {
                            selectable_index: index,
                            label: target.label.clone(),
                            marker: context_target_marker(target),
                            detail: target
                                .error
                                .as_ref()
                                .cloned()
                                .unwrap_or_else(|| target.detail.clone()),
                            unavailable: target.error.is_some(),
                        });
                        (rows, Some(group))
                    },
                )
                .0
        }
        ContextPickerStep::AppEnvironments => {
            context_switcher
                .app_environments
                .iter()
                .enumerate()
                .fold(
                    (Vec::new(), None::<bool>),
                    |(mut rows, previous_unavailable), (index, target)| {
                        let unavailable = target.error.is_some();
                        if previous_unavailable != Some(unavailable) {
                            rows.push(ContextPickerRenderRow::Section(
                                if unavailable {
                                    "Unavailable"
                                } else {
                                    "App Environments"
                                }
                                .to_string(),
                            ));
                        }
                        let detail = target.error.as_ref().cloned().unwrap_or_else(|| {
                            format!("{} - {}", target.detail, target.server_label)
                        });
                        rows.push(ContextPickerRenderRow::Item {
                            selectable_index: index,
                            label: target.label.clone(),
                            marker: app_environment_marker(target),
                            detail,
                            unavailable,
                        });
                        (rows, Some(unavailable))
                    },
                )
                .0
        }
    }
}

pub(super) fn context_picker_layout_rows(
    context_switcher: &ContextSwitcherState,
) -> Vec<Option<usize>> {
    context_picker_rows(context_switcher)
        .into_iter()
        .map(|row| match row {
            ContextPickerRenderRow::Section(_) => None,
            ContextPickerRenderRow::Item {
                selectable_index, ..
            } => Some(selectable_index),
        })
        .collect()
}

pub(super) fn context_picker_prefix_height(context_switcher: &ContextSwitcherState) -> usize {
    2 + usize::from(context_switcher.switch_running) * 2
        + usize::from(context_switcher.last_error.is_some()) * 2
}

fn context_picker_render_line(
    row: &ContextPickerRenderRow,
    selected: usize,
    label_width: usize,
    content_width: usize,
) -> Line<'static> {
    match row {
        ContextPickerRenderRow::Section(label) => SectionHeading {
            title: label,
            detail: None,
        }
        .line(&theme()),
        ContextPickerRenderRow::Item {
            selectable_index,
            label,
            marker,
            detail,
            unavailable,
        } => {
            let is_selected = *selectable_index == selected;
            let marker_width = marker
                .as_ref()
                .map(|marker| marker.chars().count() + 1)
                .unwrap_or_default();
            let fixed_width = 2 + label_width + 2;
            let detail_width = content_width
                .saturating_sub(fixed_width + marker_width + CONTEXT_PICKER_RIGHT_PADDING);
            let detail_text = if marker.is_some() {
                pad_or_ellipsis(detail, detail_width)
            } else {
                ellipsis_text(detail, detail_width)
            };
            let badge = marker
                .as_ref()
                .map(|marker| format!(" {marker}"))
                .unwrap_or_default();
            let text = format!(
                "{}  {}{}",
                pad_or_ellipsis(label, label_width),
                detail_text,
                badge
            );
            SelectableRow {
                label: &text,
                selected: is_selected,
                unavailable: *unavailable,
            }
            .line(content_width, &theme())
        }
    }
}

fn context_picker_label_width(rows: &[ContextPickerRenderRow]) -> usize {
    rows.iter()
        .filter_map(|row| match row {
            ContextPickerRenderRow::Item { label, .. } => Some(label.chars().count()),
            ContextPickerRenderRow::Section(_) => None,
        })
        .max()
        .unwrap_or(18)
        .clamp(18, 36)
}

fn ellipsis_text(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let len = text.chars().count();
    if len <= width {
        return text.to_string();
    }
    if width <= 3 {
        return text.chars().take(width).collect();
    }
    format!("{}...", text.chars().take(width - 3).collect::<String>())
}

fn pad_or_ellipsis(text: &str, width: usize) -> String {
    let text = ellipsis_text(text, width);
    let len = text.chars().count();
    if len < width {
        format!("{text}{}", " ".repeat(width - len))
    } else {
        text
    }
}

fn render_metrics_range_form(frame: &mut Frame<'_>, app: &TuiApp) {
    let Some(form) = app.metrics_range_form.as_ref() else {
        return;
    };
    let area = content_popup_rect(frame.area(), 72, 16);
    let content = OverlayFrame::content_area(area);
    let row_width = content.width as usize;
    let label_width = 10;
    let mut lines = vec![
        ActionButton {
            label: "Apply",
            selected: form.selected_field() == MetricsRangeFormField::Apply,
        }
        .line(&theme()),
        Line::default(),
    ];
    lines.extend(
        wrap_styled_line(
            Notice {
                kind: NoticeKind::Info,
                message: "Presets end at now. Absolute RFC3339 ranges pause Live refresh.",
            }
            .popup_line(&theme()),
            row_width,
        )
        .into_iter()
        .map(|line| line.alignment(Alignment::Center)),
    );
    lines.push(Line::default());

    let preset_value = MetricsRange::PRESETS
        .into_iter()
        .map(|preset| {
            let label = preset.label();
            if preset == form.preset {
                format!("[{label}]")
            } else {
                label
            }
        })
        .collect::<Vec<_>>()
        .join("  ");
    let preset_label = if form.custom {
        format!("{preset_value}  · custom active")
    } else {
        preset_value
    };
    lines.push(
        ReviewFieldRow {
            label: "Preset",
            value: &preset_label,
            label_width,
            selected: form.selected_field() == MetricsRangeFormField::Preset,
            editing: false,
        }
        .line(row_width, &theme()),
    );

    let mut cursor = None;
    for (field, label, editor) in [
        (MetricsRangeFormField::From, "From UTC", &form.from),
        (MetricsRangeFormField::To, "To UTC", &form.to),
    ] {
        let selected = form.selected_field() == field;
        let editing = selected && form.editing;
        let template = ReviewFieldRow {
            label,
            value: &editor.draft,
            label_width,
            selected,
            editing,
        };
        let value_offset = template.value_offset(row_width);
        let row_y = content.y.saturating_add(lines.len() as u16);
        let (value, cursor_column) = if editing {
            editor.viewport(row_width.saturating_sub(value_offset))
        } else {
            (editor.draft.clone(), 0)
        };
        if editing {
            cursor = Some(Position::new(
                content
                    .x
                    .saturating_add(value_offset as u16)
                    .saturating_add(cursor_column as u16),
                row_y,
            ));
        }
        lines.push(
            ReviewFieldRow {
                label,
                value: &value,
                label_width,
                selected,
                editing,
            }
            .line(row_width, &theme()),
        );
    }

    lines.push(Line::default());
    if let Some(error) = &form.error {
        lines.extend(
            wrap_styled_line(
                Notice {
                    kind: NoticeKind::Warning,
                    message: error,
                }
                .popup_line(&theme()),
                row_width,
            )
            .into_iter()
            .map(|line| line.alignment(Alignment::Center)),
        );
    }
    let normal_hints = [
        KeyHint {
            key: "↑/↓",
            label: "Field",
        },
        KeyHint {
            key: "←/→",
            label: "Preset",
        },
        KeyHint {
            key: "enter",
            label: "Apply / edit",
        },
        KeyHint {
            key: "esc",
            label: "Cancel",
        },
    ];
    let editing_hints = [
        KeyHint {
            key: "type / arrows",
            label: "Edit",
        },
        KeyHint {
            key: "enter",
            label: "Done",
        },
        KeyHint {
            key: "esc",
            label: "Cancel edit",
        },
    ];
    let footer = shortcut_line(
        if form.editing {
            &editing_hints
        } else {
            &normal_hints
        },
        &theme(),
        Alignment::Center,
    );
    OverlayFrame {
        title: Some("Metrics time range"),
    }
    .render_aligned(
        frame,
        area,
        overlay_lines_with_footer(lines, footer, content.height),
        Alignment::Left,
        &theme(),
    );
    if let Some(cursor) = cursor
        && cursor.x < content.right()
        && cursor.y < content.bottom()
    {
        frame.set_cursor_position(cursor);
    }
}

fn render_command_form(frame: &mut Frame<'_>, app: &TuiApp) {
    let Some(form) = app.command_form.as_ref() else {
        return;
    };
    let fields = command_form_rows(form);
    let preliminary_area = content_popup_rect(frame.area(), 62, frame.area().height);
    let preliminary_content = OverlayFrame::content_area(preliminary_area);
    let notice = wrap_styled_line(
        Notice {
            kind: if form.kind == CommandKind::Clean
                || form.values.post_deploy == PostDeployPolicy::Reset
                || form.values.post_deploy == PostDeployPolicy::Redeploy
            {
                NoticeKind::Warning
            } else {
                NoticeKind::Info
            },
            message: match form.kind {
                CommandKind::Plan => {
                    "Runs the real nested CLI with deploy --plan; no changes are applied."
                }
                CommandKind::Build => "Runs the real nested CLI for the full application build.",
                CommandKind::Deploy => {
                    "Runs the real nested CLI for the selected application environment."
                }
                CommandKind::Clean => {
                    "Removes all application build artifacts; source files are retained."
                }
            },
        }
        .popup_line(&theme()),
        preliminary_content.width as usize,
    );
    let desired_content_height = fields.len() as u16 + 5 + notice.len() as u16;
    let area = content_popup_rect(frame.area(), 62, desired_content_height.saturating_add(4));
    let content = OverlayFrame::content_area(area);
    let mut lines = vec![
        ActionButton {
            label: "Run",
            selected: form.selected_field() == ReviewField::Run,
        }
        .line(&theme()),
        Line::default(),
    ];
    lines.extend(notice);
    lines.push(Line::default());
    let label_width = 18;
    let row_width = content.width as usize;
    let mut cursor = None;
    for row in fields {
        let selected = row.field == form.selected_field();
        let editing = selected && form.editing.is_some();
        let template = ReviewFieldRow {
            label: row.label,
            value: &row.value,
            label_width,
            selected,
            editing,
        };
        let value_offset = template.value_offset(row_width);
        let row_y = content.y.saturating_add(lines.len() as u16);
        let (value, cursor_column) = if editing {
            form.editing
                .as_ref()
                .expect("active field editor")
                .viewport(row_width.saturating_sub(value_offset))
        } else {
            (row.value, 0)
        };
        if editing {
            cursor = Some(Position::new(
                content
                    .x
                    .saturating_add(value_offset as u16)
                    .saturating_add(cursor_column as u16),
                row_y,
            ));
        }
        lines.push(
            ReviewFieldRow {
                label: row.label,
                value: &value,
                label_width,
                selected,
                editing,
            }
            .line(row_width, &theme()),
        );
    }
    lines.push(Line::default());
    let normal_hints = [
        KeyHint {
            key: "↑/↓",
            label: "Field",
        },
        KeyHint {
            key: "space / enter",
            label: "Change",
        },
        KeyHint {
            key: "esc",
            label: "Cancel",
        },
    ];
    let editing_hints = [
        KeyHint {
            key: "type / arrows",
            label: "Edit",
        },
        KeyHint {
            key: "enter",
            label: "Apply",
        },
        KeyHint {
            key: "esc",
            label: "Cancel edit",
        },
    ];
    let footer = shortcut_line(
        if form.editing.is_some() {
            &editing_hints
        } else {
            &normal_hints
        },
        &theme(),
        Alignment::Center,
    );
    let title = format!("Review {}", form.kind.title());
    OverlayFrame {
        title: Some(&title),
    }
    .render_aligned(
        frame,
        area,
        overlay_lines_with_footer(lines, footer, content.height),
        Alignment::Left,
        &theme(),
    );
    if let Some(cursor) = cursor
        && cursor.x < content.right()
        && cursor.y < content.bottom()
    {
        frame.set_cursor_position(cursor);
    }
}

pub(super) struct ReviewRenderRow {
    field: ReviewField,
    pub(super) label: &'static str,
    value: String,
}

fn toggle_value(enabled: bool) -> String {
    if enabled {
        "[x]".to_string()
    } else {
        "[ ]".to_string()
    }
}

fn shown_value(value: &str) -> String {
    if value.is_empty() {
        "<default>".to_string()
    } else {
        value.to_string()
    }
}

pub(super) fn command_form_rows(form: &CommandReviewForm) -> Vec<ReviewRenderRow> {
    form.fields()
        .iter()
        .copied()
        .filter(|field| *field != ReviewField::Run)
        .map(|field| {
            let (label, value) = match field {
                ReviewField::Yes => ("--yes", toggle_value(form.values.yes)),
                ReviewField::SkipCheck => ("skip check", toggle_value(form.values.skip_check)),
                ReviewField::ForceBuild => ("force build", toggle_value(form.values.force_build)),
                ReviewField::FullDiff => ("full diff", toggle_value(form.values.full_diff)),
                ReviewField::RollbackVersion => (
                    "rollback version",
                    shown_value(&form.values.rollback_version),
                ),
                ReviewField::RollbackRevision => (
                    "rollback revision",
                    shown_value(&form.values.rollback_revision),
                ),
                ReviewField::PostDeploy => {
                    ("post deploy", form.values.post_deploy.label().to_string())
                }
                _ => unreachable!("command review field"),
            };
            ReviewRenderRow {
                field,
                label,
                value,
            }
        })
        .collect()
}

fn render_session_form(frame: &mut Frame<'_>, app: &TuiApp) {
    let Some(form) = app.session_form.as_ref() else {
        return;
    };
    let (title, notice, error) = match form {
        SessionReviewForm::Server { restart, error, .. } => (
            if *restart {
                "Review Server restart"
            } else {
                "Review Server start"
            },
            "Starts the local server in a nested CLI PTY.",
            error.as_deref(),
        ),
        SessionReviewForm::Repl { restart, .. } => (
            if *restart {
                "Review REPL restart"
            } else {
                "Review REPL start"
            },
            "Starts the interactive REPL in a persistent nested CLI PTY.",
            None,
        ),
    };
    let fields = session_form_rows(form);
    let preliminary_area = content_popup_rect(frame.area(), 68, frame.area().height);
    let preliminary_content = OverlayFrame::content_area(preliminary_area);
    let notice = wrap_styled_line(
        Notice {
            kind: NoticeKind::Info,
            message: notice,
        }
        .popup_line(&theme()),
        preliminary_content.width as usize,
    );
    let error = error.map(|message| {
        wrap_styled_line(
            Notice {
                kind: NoticeKind::Error,
                message,
            }
            .popup_line(&theme()),
            preliminary_content.width as usize,
        )
    });
    let error_height = error
        .as_ref()
        .map(|lines| lines.len() as u16 + 1)
        .unwrap_or_default();
    let desired_content_height = fields.len() as u16 + 5 + notice.len() as u16 + error_height;
    let area = content_popup_rect(frame.area(), 68, desired_content_height.saturating_add(4));
    let content = OverlayFrame::content_area(area);
    let mut lines = vec![
        ActionButton {
            label: "Run",
            selected: form.selected_field() == ReviewField::Run,
        }
        .line(&theme()),
        Line::default(),
    ];
    lines.extend(notice);
    lines.push(Line::default());
    if let Some(error) = error {
        lines.extend(error);
        lines.push(Line::default());
    }
    let label_width = 22;
    let row_width = content.width as usize;
    let mut cursor = None;
    for row in fields {
        let selected = row.field == form.selected_field();
        let editing = selected && form.editing().is_some();
        let template = ReviewFieldRow {
            label: row.label,
            value: &row.value,
            label_width,
            selected,
            editing,
        };
        let value_offset = template.value_offset(row_width);
        let row_y = content.y.saturating_add(lines.len() as u16);
        let (value, cursor_column) = if editing {
            form.editing()
                .expect("active field editor")
                .viewport(row_width.saturating_sub(value_offset))
        } else {
            (row.value, 0)
        };
        if editing {
            cursor = Some(Position::new(
                content
                    .x
                    .saturating_add(value_offset as u16)
                    .saturating_add(cursor_column as u16),
                row_y,
            ));
        }
        lines.push(
            ReviewFieldRow {
                label: row.label,
                value: &value,
                label_width,
                selected,
                editing,
            }
            .line(row_width, &theme()),
        );
    }
    lines.push(Line::default());
    let normal_hints = [
        KeyHint {
            key: "↑/↓",
            label: "Field",
        },
        KeyHint {
            key: "space / enter",
            label: "Change",
        },
        KeyHint {
            key: "esc",
            label: "Cancel",
        },
    ];
    let editing_hints = [
        KeyHint {
            key: "type / arrows",
            label: "Edit",
        },
        KeyHint {
            key: "enter",
            label: "Apply",
        },
        KeyHint {
            key: "esc",
            label: "Cancel edit",
        },
    ];
    let footer = shortcut_line(
        if form.editing().is_some() {
            &editing_hints
        } else {
            &normal_hints
        },
        &theme(),
        Alignment::Center,
    );
    OverlayFrame { title: Some(title) }.render_aligned(
        frame,
        area,
        overlay_lines_with_footer(lines, footer, content.height),
        Alignment::Left,
        &theme(),
    );
    if let Some(cursor) = cursor
        && cursor.x < content.right()
        && cursor.y < content.bottom()
    {
        frame.set_cursor_position(cursor);
    }
}

pub(super) fn session_form_rows(form: &SessionReviewForm) -> Vec<ReviewRenderRow> {
    form.fields()
        .iter()
        .copied()
        .filter(|field| *field != ReviewField::Run)
        .map(|field| {
            let (label, value) = match form {
                SessionReviewForm::Server { values, .. } => match field {
                    ReviewField::Clean => ("clean", toggle_value(values.clean)),
                    ReviewField::Yes => ("--yes", toggle_value(values.yes)),
                    ReviewField::SystemMemory => {
                        ("system memory", shown_value(&values.system_memory_override))
                    }
                    ReviewField::RouterAddress => {
                        ("router address", shown_value(&values.router_address))
                    }
                    ReviewField::RouterPort => ("router port", shown_value(&values.router_port)),
                    ReviewField::CustomRequestPort => (
                        "custom request port",
                        shown_value(&values.custom_request_port),
                    ),
                    ReviewField::McpPort => ("MCP port", shown_value(&values.mcp_port)),
                    ReviewField::PortsFile => ("ports file", shown_value(&values.ports_file)),
                    ReviewField::DataDirectory => ("data directory", shown_value(&values.data_dir)),
                    ReviewField::AgentFilesystemRoot => (
                        "agent filesystem root",
                        shown_value(&values.agent_filesystem_root),
                    ),
                    _ => unreachable!("server review field"),
                },
                SessionReviewForm::Repl { values, .. } => match field {
                    ReviewField::Yes => ("--yes", toggle_value(values.yes)),
                    ReviewField::Language => ("language", shown_value(&values.language)),
                    ReviewField::StreamLogs => ("stream logs", toggle_value(values.stream_logs)),
                    ReviewField::AutomaticImports => {
                        ("automatic imports", toggle_value(values.auto_imports))
                    }
                    ReviewField::PostDeploy => {
                        ("post deploy", values.post_deploy.label().to_string())
                    }
                    _ => unreachable!("REPL review field"),
                },
            };
            ReviewRenderRow {
                field,
                label,
                value,
            }
        })
        .collect()
}

fn render_jobs(frame: &mut Frame<'_>, app: &TuiApp) {
    let area = adaptive_data_popup_rect(frame.area(), 52, 12);
    let content = OverlayFrame::content_area(area);
    let capacity = content.height.saturating_sub(3).max(1) as usize;
    let mut jobs = app.command_run.iter().collect::<Vec<_>>();
    jobs.extend(app.completed_jobs.iter());
    let selected = app.selected_job.min(jobs.len().saturating_sub(1));
    let start = selected.saturating_sub(capacity.saturating_sub(1));
    let mut lines = Vec::new();
    if jobs.is_empty() {
        lines.push(
            Notice {
                kind: NoticeKind::Empty,
                message: "No finite Jobs have run in this session",
            }
            .line(&theme()),
        );
    } else {
        for (offset, run) in jobs.iter().skip(start).take(capacity).enumerate() {
            let elapsed = run.elapsed().as_secs_f32();
            let label = format!(
                "#{:<3} {:<8} {:<11} {:>6.1}s  {}",
                run.id,
                run.kind.title(),
                run.status.title(),
                elapsed,
                run.launch_context
            );
            lines.push(
                SelectableRow {
                    label: &label,
                    selected: start + offset == selected,
                    unavailable: false,
                }
                .line(content.width as usize, &theme()),
            );
        }
    }
    lines.push(Line::default());
    let footer = shortcut_line(
        &[
            KeyHint {
                key: "↑/↓",
                label: "Navigate",
            },
            KeyHint {
                key: "enter",
                label: "Open output",
            },
            KeyHint {
                key: "esc",
                label: "Close",
            },
        ],
        &theme(),
        Alignment::Center,
    );
    OverlayFrame {
        title: Some("Jobs · latest 20 completed"),
    }
    .render(
        frame,
        area,
        overlay_lines_with_footer(lines, footer, content.height),
        &theme(),
    );
}

fn render_quit_blocked(frame: &mut Frame<'_>, app: &TuiApp) {
    let mut active = Vec::new();
    if app.command_is_running() {
        active.push("finite Job");
    }
    if app.server.run.is_running() {
        active.push("Server");
    }
    if app.repl.is_running() {
        active.push("REPL");
    }
    let message = format!("Still running: {}.", active.join(", "));
    let mut choices = ActionButton {
        label: "Return",
        selected: app.quit_choice == QuitChoice::Return,
    }
    .spans(&theme());
    choices.push(Span::raw("   "));
    choices.extend(
        ActionButton {
            label: "Force quit",
            selected: app.quit_choice == QuitChoice::ForceQuit,
        }
        .spans(&theme()),
    );
    let lines = vec![
        Notice {
            kind: NoticeKind::Warning,
            message: &message,
        }
        .line(&theme()),
        Line::default(),
        Notice {
            kind: NoticeKind::Info,
            message: "Force quit stops all TUI-owned processes.",
        }
        .popup_line(&theme()),
        Line::default(),
        Line::from(choices).alignment(Alignment::Center),
        Line::default(),
        shortcut_line(
            &[
                KeyHint {
                    key: "←/→ / tab",
                    label: "Choose",
                },
                KeyHint {
                    key: "enter",
                    label: "Confirm",
                },
                KeyHint {
                    key: "esc",
                    label: "Return",
                },
            ],
            &theme(),
            Alignment::Center,
        ),
    ];
    let area = content_popup_rect(frame.area(), 58, lines.len() as u16 + 4);
    OverlayFrame {
        title: Some("Quit with active work"),
    }
    .render_aligned(frame, area, lines, Alignment::Left, &theme());
}

fn render_agent_actions(frame: &mut Frame<'_>, app: &TuiApp) {
    let Some(state) = app.agent_actions.as_ref() else {
        return;
    };
    let area = content_popup_rect(frame.area(), 52, 12);
    let content = OverlayFrame::content_area(area);
    let identity = format!("{}/{}", state.identity.component, state.identity.agent_id);
    let mut lines = vec![
        Line::from(Span::styled(
            fit_middle(&identity, content.width as usize),
            Style::default()
                .fg(theme().text_secondary)
                .add_modifier(Modifier::BOLD),
        ))
        .alignment(Alignment::Center),
        Line::default(),
    ];
    lines.extend(
        AgentAction::ALL
            .into_iter()
            .enumerate()
            .map(|(index, action)| {
                let selected = index == state.selected;
                Line::from(vec![
                    Span::styled(
                        if selected { "▌ " } else { "  " },
                        Style::default().fg(if selected {
                            theme().accent
                        } else {
                            theme().text_muted
                        }),
                    ),
                    Span::styled(
                        action.label(),
                        Style::default()
                            .fg(if selected {
                                theme().text
                            } else {
                                theme().text_secondary
                            })
                            .bg(if selected {
                                theme().table_selected_even_background
                            } else {
                                theme().surface
                            }),
                    ),
                ])
            }),
    );
    lines.push(Line::default());
    lines.push(shortcut_line(
        &[
            KeyHint {
                key: "↑/↓",
                label: "Choose",
            },
            KeyHint {
                key: "enter",
                label: "Open",
            },
            KeyHint {
                key: "esc",
                label: "Close",
            },
        ],
        &theme(),
        Alignment::Center,
    ));
    OverlayFrame {
        title: Some("Agent actions"),
    }
    .render_aligned(frame, area, lines, Alignment::Left, &theme());
}

fn render_palette(frame: &mut Frame<'_>, app: &TuiApp) {
    let matches = app.palette_matches();
    let area = palette_popup_rect(frame.area(), app);
    let content = OverlayFrame::content_area(area);
    let scope_width = content.width / 2;
    app.geometry.add_region(
        RegionKind::PaletteAll,
        Rect::new(content.x, content.y, scope_width, content.height.min(1)),
    );
    app.geometry.add_region(
        RegionKind::PaletteContext,
        Rect::new(
            content.x.saturating_add(scope_width),
            content.y,
            content.width.saturating_sub(scope_width),
            content.height.min(1),
        ),
    );
    let action_capacity = content.height.saturating_sub(5).max(1) as usize;
    let overflow = matches.len() > action_capacity;
    let content_width = content.width.saturating_sub(u16::from(overflow)) as usize;
    let selected = app.palette.selected.min(matches.len().saturating_sub(1));
    let visible_count = action_capacity.min(matches.len());
    let start = selected.saturating_sub(visible_count.saturating_sub(1));
    let visible_matches = matches
        .iter()
        .skip(start)
        .take(visible_count)
        .cloned()
        .collect::<Vec<_>>();
    let scope_line = Line::from(vec![
        Span::styled("Scope  ", Style::default().fg(theme().text_muted)),
        Span::styled(
            if app.palette.scope == PaletteScope::All {
                "[All]"
            } else {
                " All "
            },
            if app.palette.scope == PaletteScope::All {
                Style::default()
                    .fg(theme().accent_hover)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme().text_muted)
            },
        ),
        Span::raw("  "),
        Span::styled(
            if app.palette.scope == PaletteScope::Context {
                "[Context]"
            } else {
                " Context "
            },
            if app.palette.scope == PaletteScope::Context {
                Style::default()
                    .fg(theme().accent_hover)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme().text_muted)
            },
        ),
    ]);
    let search = SearchInput {
        query: &app.palette.query,
        placeholder: "type to search commands",
    };
    let mut lines = vec![
        scope_line,
        search.line(content_width, &theme()),
        Line::default(),
    ];

    if matches.is_empty() {
        lines.push(
            Notice {
                kind: NoticeKind::Empty,
                message: "No matching commands",
            }
            .line(&theme()),
        );
    } else {
        for (index, matched) in visible_matches.iter().enumerate() {
            let action = &matched.action;
            let availability = app.action_availability(action);
            let description = palette_action_description(app, action);
            let visual = theme();
            lines.push(
                CommandRow {
                    category: palette_category_marker(
                        action.category,
                        matched.category_matched,
                        &visual,
                    ),
                    risk: palette_risk_marker(action.risk(), &visual),
                    label: action.label,
                    shortcut: action.shortcut,
                    description: &description,
                    label_matches: &matched.label_matches,
                    shortcut_matches: &matched.shortcut_matches,
                    description_matches: &matched.description_matches,
                    selected: start + index == selected,
                    unavailable: availability.is_unavailable(),
                }
                .line(content_width, &visual),
            );
        }
    }
    lines.push(Line::default());
    let footer = shortcut_line(
        &[
            KeyHint {
                key: "↑/↓",
                label: "Navigate",
            },
            KeyHint {
                key: "enter",
                label: "Run",
            },
            KeyHint {
                key: "←/→",
                label: "All / Context",
            },
            KeyHint {
                key: "esc",
                label: "Close",
            },
        ],
        &theme(),
        Alignment::Center,
    );
    let lines = overlay_lines_with_footer(lines, footer, content.height);
    OverlayFrame {
        title: Some("Commands"),
    }
    .render(frame, area, lines, &theme());
    if overflow {
        render_overlay_scrollbar(
            frame,
            Rect {
                y: content.y.saturating_add(3),
                height: content.height.saturating_sub(5),
                ..content
            },
            matches.len(),
            selected,
        );
    }
    if content_width > 0 && content.height > 1 {
        frame.set_cursor_position(Position::new(
            content
                .x
                .saturating_add(search.cursor_column(content_width) as u16),
            content.y.saturating_add(1),
        ));
    }
}

pub(super) fn palette_popup_rect(area: Rect, app: &TuiApp) -> Rect {
    const MINIMUM_WIDTH: usize = 64;
    const MINIMUM_HEIGHT: usize = 10;
    const FRAME_WIDTH: usize = 4;
    const FRAME_HEIGHT: usize = 9;
    const COMMAND_PREFIX_WIDTH: usize = 6;
    const MINIMUM_LABEL_WIDTH: usize = 16;
    const MAXIMUM_LABEL_WIDTH: usize = 28;
    const SHORTCUT_WIDTH: usize = 16;
    const COLUMN_GAP_WIDTH: usize = 1;
    const MAXIMUM_DESCRIPTION_WIDTH: usize = 48;

    let actions = palette_actions(PaletteScope::All, app);
    let desired_content_width = actions
        .iter()
        .map(|action| {
            let label_width = UnicodeWidthStr::width(action.label)
                .clamp(MINIMUM_LABEL_WIDTH, MAXIMUM_LABEL_WIDTH);
            let shortcut_width = usize::from(action.shortcut.is_some()) * SHORTCUT_WIDTH;
            let gap_width = COLUMN_GAP_WIDTH * (1 + usize::from(action.shortcut.is_some()));
            let description_width =
                UnicodeWidthStr::width(palette_action_description(app, action).as_str())
                    .min(MAXIMUM_DESCRIPTION_WIDTH);
            COMMAND_PREFIX_WIDTH
                + gap_width
                + (label_width * 3).max(MAXIMUM_LABEL_WIDTH + shortcut_width + description_width)
        })
        .max()
        .unwrap_or_default();
    let desired_width = (desired_content_width + FRAME_WIDTH).max(MINIMUM_WIDTH);
    let desired_height = (actions.len().max(1) + FRAME_HEIGHT).max(MINIMUM_HEIGHT);

    content_popup_rect(
        area,
        adaptive_palette_dimension(area.width, desired_width, MINIMUM_WIDTH),
        adaptive_palette_dimension(area.height, desired_height, MINIMUM_HEIGHT),
    )
}

fn adaptive_palette_dimension(available: u16, desired: usize, minimum: usize) -> u16 {
    if available <= 2 {
        return available;
    }
    let available = usize::from(available);
    let margin_cap = available.saturating_sub(2);
    let percentage_cap = available.saturating_mul(85) / 100;
    let cap = percentage_cap.max(minimum.min(margin_cap)).min(margin_cap);
    desired.max(minimum.min(cap)).min(cap) as u16
}

pub(super) fn palette_category_marker(
    category: ActionCategory,
    matched: bool,
    visual: &TuiVisualStyle,
) -> CommandMarker<'static> {
    let (glyph, color) = match category {
        ActionCategory::GoTo => ("→", visual.info),
        ActionCategory::Run => ("▶", visual.accent),
        ActionCategory::View => ("▦", visual.text_secondary),
        ActionCategory::Explore => ("⌕", visual.success),
        ActionCategory::Tui => ("•", visual.text_muted),
    };
    CommandMarker {
        glyph,
        style: Style::default().fg(color),
        matched,
    }
}

fn palette_risk_marker(
    risk: ActionRisk,
    visual: &TuiVisualStyle,
) -> Option<CommandMarker<'static>> {
    let color = match risk {
        ActionRisk::Disruptive => visual.marker,
        ActionRisk::Destructive => visual.error,
        ActionRisk::ReadOnly | ActionRisk::RoutineWrite => return None,
    };
    Some(CommandMarker {
        glyph: "!",
        style: Style::default().fg(color),
        matched: false,
    })
}

fn overlay_lines_with_footer(
    mut body: Vec<Line<'static>>,
    footer: Line<'static>,
    height: u16,
) -> Vec<Line<'static>> {
    if height == 0 {
        return Vec::new();
    }
    let body_height = height.saturating_sub(1) as usize;
    body.truncate(body_height);
    body.resize(body_height, Line::default());
    body.push(footer);
    body
}

fn render_overlay_scrollbar(
    frame: &mut Frame<'_>,
    area: Rect,
    content_length: usize,
    position: usize,
) {
    if area.width == 0 || area.height == 0 || content_length <= area.height as usize {
        return;
    }
    let mut state = ScrollbarState::new(content_length)
        .position(position)
        .viewport_content_length(area.height as usize);
    render_scrollbar(
        frame,
        PaneScrollbarSlot {
            area: Rect {
                x: area.right().saturating_sub(1),
                width: 1,
                ..area
            },
        },
        &mut state,
        &theme(),
    );
}

pub(super) fn centered_rect_fixed(width: u16, height: u16, area: Rect) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
}
