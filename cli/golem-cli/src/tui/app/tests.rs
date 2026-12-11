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
use crate::command::GolemCliCommand;
use crate::config::{AuthenticationConfig, Profile, ProfileName};
use crate::log::{LogContext, Output, logln};
use crate::model::local_observability::{
    LocalMetricDashboardPanel, LocalMetricDashboardPanelKind, LocalMetricDashboardResponse,
    LocalMetricDashboardSeries, LocalMetricDashboardStat, LocalMetricFamily, LocalMetricKind,
    LocalMetricSample, LocalMetricSamplesResponse, LocalMetricSeries, LocalMetricSource,
    LocalMetricTemporality, LocalMetricTimeRange, LocalObservabilityCapability,
    LocalObservabilityStatus,
};
use clap::Parser;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;
use test_r::test;
use url::Url;

#[test]
fn renders_dashboard_frame() {
    let app = test_app();
    let frame = render_app_text(&app);

    assert!(
        frame
            .lines()
            .next()
            .is_some_and(|line| line.starts_with('┌')),
        "{frame}"
    );
    assert!(frame.contains("GOLEM"), "{frame}");
    assert!(
        frame
            .lines()
            .next()
            .is_some_and(|line| line.contains("sample-app/local/local")),
        "{frame}"
    );
    assert!(frame.contains("Agents / Overview"), "{frame}");
    assert!(!frame.contains(" Build "), "{frame}");
    assert!(!frame.contains(" Deploy "), "{frame}");
}

#[test]
fn renders_active_tab() {
    let app = test_app();
    let frame = render_app_text(&app);

    assert!(frame.contains("[ Ops ]"), "{frame}");
    assert!(!frame.contains("Home"), "{frame}");
    assert!(frame.contains("( Dev )"), "{frame}");
}

#[test]
fn dev_and_ops_use_the_same_context_only_header() {
    let ops = test_app();
    let ops_buffer = render_app_buffer_at(&ops, 120, 30);
    let ops_text = render_buffer_text(&ops_buffer);
    let ops_header = ops_text.lines().next().unwrap_or_default().to_string();

    let mut dev = test_app();
    dev.active_workspace = Workspace::Dev;
    dev.dev_primary = DevView::BuildDeploy;
    dev.dev_focus = DevView::BuildDeploy;
    dev.layout.dev_visible = [false, false, false];
    dev.command_run = Some(CommandRun::new(
        1,
        CommandKind::Build,
        vec!["build".to_string()],
        CommandOptions::default(),
        "sample-app:local".to_string(),
    ));
    dev.server.run.status = ServerStatus::Running;
    dev.repl.run.status = ReplStatus::Running;
    let dev_buffer = render_app_buffer_at(&dev, 120, 30);
    let dev_text = render_buffer_text(&dev_buffer);
    let dev_header = dev_text.lines().next().unwrap_or_default().to_string();

    assert_eq!(dev_header, ops_header);
    assert!(ops_header.starts_with("┌ GOLEM · sample-app/local/local"));
    for excluded in [
        "[Dev]",
        "[Ops]",
        "job",
        "repl",
        "Build & Deploy",
        "Overview",
    ] {
        assert!(!ops_header.contains(excluded), "{ops_header}");
    }
    assert_eq!(ops_buffer[(2, 0)].fg, theme().accent);
    assert_eq!(ops_buffer[(2, 0)].bg, theme().surface);
}

#[test]
fn compact_header_uses_the_locked_context_path() {
    let app = test_app();
    let frame = render_app_text_at(&app, 32, 12);
    let header = frame.lines().next().unwrap_or_default();

    assert!(
        header.starts_with("┌ GOLEM · sample-app/local/local"),
        "{frame}"
    );
    assert!(!header.contains("Ops"), "{frame}");
}

#[test]
fn dev_panes_use_shared_titles_boundaries_and_status_colors() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;
    app.dev_primary = DevView::BuildDeploy;
    app.dev_focus = DevView::BuildDeploy;
    app.layout.dev_visible = [false, true, false];
    app.command_run = Some(CommandRun::new(
        1,
        CommandKind::Build,
        vec!["build".to_string()],
        CommandOptions::default(),
        "sample-app:local".to_string(),
    ));

    let buffer = render_app_buffer_at(&app, 120, 30);
    let text = render_buffer_text(&buffer);
    let build_body = snapshot_region(&app, RegionKind::DevViewBody(DevView::BuildDeploy));
    let divider = snapshot_region(&app, RegionKind::DevPrimarySplit);

    assert!(text.contains("[ Build & Deploy ]"), "{text}");
    assert!(text.contains("( Server )"), "{text}");
    assert!(!text.contains("tab focus"), "{text}");
    assert_eq!(buffer[(2, 1)].fg, theme().accent_hover);
    assert_eq!(buffer[(build_body.x, build_body.y)].symbol(), "│");
    assert_eq!(
        buffer[(build_body.x, build_body.y)].fg,
        theme().border_subtle
    );
    assert_eq!(buffer[(build_body.x, build_body.y)].bg, theme().surface);
    assert_eq!(buffer[(build_body.x + 1, build_body.y)].symbol(), "●");
    assert_eq!(buffer[(build_body.x + 1, build_body.y)].fg, theme().success);
    assert_eq!(buffer[(build_body.x + 1, build_body.y)].bg, theme().surface);
    assert_eq!(buffer[(divider.x, divider.y + 1)].symbol(), "│");
    assert_eq!(buffer[(divider.x, divider.y + 1)].fg, theme().border_subtle);
    assert_eq!(buffer[(divider.x, divider.y + 1)].bg, theme().surface);
}

#[test]
fn lifecycle_statuses_follow_shared_semantic_colors() {
    for status in [
        CommandStatus::Running,
        CommandStatus::Cancelling,
        CommandStatus::Succeeded,
    ] {
        assert_eq!(command_status_kind(status), StatusKind::Running);
    }
    for status in [
        ServerStatus::Starting,
        ServerStatus::Running,
        ServerStatus::Stopping,
    ] {
        assert_eq!(server_status_kind(status), StatusKind::Running);
    }
    for status in [
        ReplStatus::Starting,
        ReplStatus::Running,
        ReplStatus::Stopping,
    ] {
        assert_eq!(repl_status_kind(status), StatusKind::Running);
    }
    assert_eq!(server_status_kind(ServerStatus::Stopped), StatusKind::Idle);
    assert_eq!(repl_status_kind(ReplStatus::Failed), StatusKind::Failed);
    assert_eq!(
        command_status_kind(CommandStatus::Killed),
        StatusKind::Failed
    );
}

#[test]
fn dev_shell_renders_all_recursive_layouts_at_supported_extremes() {
    for placement in [layout::PanePlacement::Right, layout::PanePlacement::Bottom] {
        for (width, height) in [(160, 40), (100, 16), (60, 24), (1, 1)] {
            let mut app = test_app();
            app.active_workspace = Workspace::Dev;
            app.dev_primary = DevView::BuildDeploy;
            app.dev_focus = DevView::BuildDeploy;
            app.layout.dev_visible = [false, true, true];
            app.layout.dev_placement = placement;

            let _ = render_app_text_at(&app, width, height);
        }
    }
}

#[test]
fn dev_navigation_adds_and_focuses_without_replacing_the_main_view() {
    let mut app = test_app();
    app.dev_primary = DevView::BuildDeploy;
    app.dev_focus = DevView::BuildDeploy;
    app.layout.dev_visible = [true, false, false];

    app.open_dev_workspace(DevView::Server);

    assert_eq!(app.active_workspace, Workspace::Dev);
    assert_eq!(app.dev_primary, DevView::BuildDeploy);
    assert_eq!(app.dev_focus, DevView::Server);
    assert_eq!(
        app.layout.visible_dev_views(app.dev_primary),
        vec![DevView::BuildDeploy, DevView::Server]
    );
}

#[test]
fn dev_view_toggles_keep_one_view_and_promote_the_focused_replacement() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;
    app.dev_primary = DevView::BuildDeploy;
    app.dev_focus = DevView::BuildDeploy;
    app.layout.dev_visible = [true, false, false];

    assert!(!app.toggle_dev_view(DevView::BuildDeploy));
    app.open_dev_workspace(DevView::Server);
    assert!(app.toggle_dev_view(DevView::BuildDeploy));

    assert_eq!(app.dev_primary, DevView::Server);
    assert_eq!(app.dev_focus, DevView::Server);
    assert_eq!(
        app.layout.visible_dev_views(app.dev_primary),
        vec![DevView::Server]
    );
}

#[test]
fn promoting_the_focused_dev_view_preserves_every_visible_view() {
    let mut app = test_app();
    app.dev_primary = DevView::BuildDeploy;
    app.dev_focus = DevView::BuildDeploy;
    app.layout.dev_visible = [true, false, false];
    app.open_dev_workspace(DevView::Server);
    app.open_dev_workspace(DevView::Repl);

    app.make_focused_dev_view_primary();

    assert_eq!(app.dev_primary, DevView::Repl);
    assert_eq!(app.dev_focus, DevView::Repl);
    assert_eq!(
        app.layout.visible_dev_views(app.dev_primary),
        vec![DevView::Repl, DevView::BuildDeploy, DevView::Server]
    );
}

#[test]
fn stacked_title_row_is_the_split_and_supports_click_or_drag() {
    let mut click_app = test_app();
    click_app.active_workspace = Workspace::Dev;
    click_app.dev_primary = DevView::BuildDeploy;
    click_app.dev_focus = DevView::BuildDeploy;
    click_app.layout.dev_visible = [true, false, false];
    click_app.layout.dev_placement = layout::PanePlacement::Bottom;
    click_app.layout.set_dev_visible(DevView::Server, true);
    let frame = render_app_text_at(&click_app, 120, 32);
    let divider = snapshot_region(&click_app, RegionKind::DevPrimarySplit);
    let server_title = snapshot_region(&click_app, RegionKind::DevViewTitle(DevView::Server));
    assert_eq!(divider.y, server_title.y);
    assert_eq!(divider.height, 1);
    assert!(
        !frame
            .lines()
            .nth(usize::from(divider.y))
            .unwrap_or_default()
            .contains('━'),
        "stacked title row must not add a second resize-grip language: {frame}"
    );

    let title_x = server_title.x.saturating_add(2);
    click_app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            title_x,
            server_title.y,
        ),
        None,
    );
    assert_eq!(click_app.dev_focus, DevView::BuildDeploy);
    click_app.handle_mouse(
        mouse(
            MouseEventKind::Up(MouseButton::Left),
            title_x,
            server_title.y,
        ),
        None,
    );
    assert_eq!(click_app.dev_focus, DevView::Server);

    let mut drag_app = test_app();
    drag_app.active_workspace = Workspace::Dev;
    drag_app.dev_primary = DevView::BuildDeploy;
    drag_app.dev_focus = DevView::BuildDeploy;
    drag_app.layout.dev_visible = [true, false, false];
    drag_app.layout.dev_placement = layout::PanePlacement::Bottom;
    drag_app.layout.set_dev_visible(DevView::Server, true);
    render_app_text_at(&drag_app, 120, 32);
    let divider = snapshot_region(&drag_app, RegionKind::DevPrimarySplit);
    let before = drag_app.layout.dev_primary_ratio;
    drag_app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            divider.x + 2,
            divider.y,
        ),
        None,
    );
    drag_app.handle_mouse(
        mouse(
            MouseEventKind::Drag(MouseButton::Left),
            divider.x + 2,
            divider.y.saturating_add(2),
        ),
        None,
    );
    drag_app.handle_mouse(
        mouse(
            MouseEventKind::Up(MouseButton::Left),
            divider.x + 2,
            divider.y.saturating_add(2),
        ),
        None,
    );
    assert_ne!(drag_app.layout.dev_primary_ratio, before);
    assert_eq!(drag_app.dev_focus, DevView::BuildDeploy);
}

#[test]
fn recursive_pane_junctions_match_right_and_bottom_layouts() {
    for (placement, expected) in [
        (layout::PanePlacement::Right, "├"),
        (layout::PanePlacement::Bottom, "┬"),
    ] {
        let mut app = test_app();
        app.active_workspace = Workspace::Dev;
        app.dev_primary = DevView::BuildDeploy;
        app.dev_focus = DevView::BuildDeploy;
        app.layout.dev_visible = [false, true, true];
        app.layout.dev_placement = placement;

        let buffer = render_app_buffer_at(&app, 120, 30);
        let primary = snapshot_region(&app, RegionKind::DevPrimarySplit);
        let secondary = snapshot_region(&app, RegionKind::DevSecondarySplit);
        let (x, y) = match placement {
            layout::PanePlacement::Right => (primary.x, secondary.y),
            layout::PanePlacement::Bottom => (secondary.x, secondary.y),
        };

        assert_eq!(buffer[(x, y)].symbol(), expected);
        assert_eq!(buffer[(x, y)].fg, theme().border_subtle);
        assert_eq!(buffer[(x, y)].bg, theme().surface);
    }
}

#[test]
fn dev_terminal_scrollbars_use_the_shared_trailing_slot() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;
    app.dev_primary = DevView::BuildDeploy;
    app.dev_focus = DevView::BuildDeploy;
    app.layout.dev_visible = [false, false, false];
    app.command_run = Some(CommandRun::new(
        1,
        CommandKind::Build,
        vec!["build".to_string()],
        CommandOptions::default(),
        "sample-app:local".to_string(),
    ));
    for index in 0..60 {
        app.append_command_output(format!("line {index}\r\n").as_bytes());
    }

    let buffer = render_app_buffer_at(&app, 80, 18);
    let body = snapshot_region(&app, RegionKind::DevViewBody(DevView::BuildDeploy));
    let scrollbar_x = body.right().saturating_sub(1);

    assert_eq!(buffer[(scrollbar_x, body.y + 1)].bg, theme().surface);
    assert!(
        [theme().text_muted, theme().text_faint].contains(&buffer[(scrollbar_x, body.y + 1)].fg)
    );
    assert_ne!(buffer[(scrollbar_x, body.y + 1)].symbol(), "0");
}

#[test]
fn terminal_scrollbar_dragging_scrolls_without_resizing_the_pane() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;
    app.dev_primary = DevView::BuildDeploy;
    app.dev_focus = DevView::BuildDeploy;
    app.layout.dev_visible = [true, true, false];
    app.server.run.status = ServerStatus::Running;
    for index in 0..80 {
        app.server
            .run
            .terminal
            .feed(format!("server line {index}\r\n").as_bytes());
    }

    render_app_text_at(&app, 120, 30);
    let scrollbar = snapshot_region(
        &app,
        RegionKind::Scrollbar(ScrollbarTarget::Dev(DevView::Server)),
    );
    let ratio = app.layout.dev_primary_ratio;
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            scrollbar.x,
            scrollbar.y,
        ),
        None,
    );

    assert!(app.server.run.terminal.scrollback() > 0);
    assert_eq!(app.dev_focus, DevView::Server);
    assert_eq!(app.layout.dev_primary_ratio, ratio);

    app.handle_mouse(
        mouse(
            MouseEventKind::Drag(MouseButton::Left),
            scrollbar.x,
            scrollbar.bottom().saturating_sub(1),
        ),
        None,
    );
    app.handle_mouse(
        mouse(
            MouseEventKind::Up(MouseButton::Left),
            scrollbar.x,
            scrollbar.bottom().saturating_sub(1),
        ),
        None,
    );

    assert_eq!(app.server.run.terminal.scrollback(), 0);
    assert_eq!(app.layout.dev_primary_ratio, ratio);
    assert!(app.scrollbar_dragging.is_none());
}

#[test]
fn agent_list_scrollbar_click_selects_the_corresponding_loaded_row() {
    let mut app = test_app();
    app.ops.agents.agents = (0..60)
        .map(|index| {
            let mut agent = sample_agents()[0].clone();
            agent.agent_id = format!("cart-{index:02}");
            agent
        })
        .collect();

    render_app_text_at(&app, 100, 24);
    let scrollbar = snapshot_region(&app, RegionKind::Scrollbar(ScrollbarTarget::OpsList));
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            scrollbar.x,
            scrollbar.bottom().saturating_sub(1),
        ),
        None,
    );

    assert_eq!(app.ops.agents.selected, 59);
    assert_eq!(app.ops.agents.table.selected, 59);
    assert_eq!(app.ops.agents.focus, AgentOverviewFocus::List);
}

#[test]
fn hidden_dev_sessions_publish_status_without_leaking_terminal_content_into_ops() {
    let mut app = test_app();
    app.command_run = Some(CommandRun::new(
        1,
        CommandKind::Build,
        vec!["build".to_string()],
        CommandOptions::default(),
        "sample-app:local".to_string(),
    ));
    app.server.run.status = ServerStatus::Running;
    app.repl.run.status = ReplStatus::Running;

    let frame = render_app_text(&app);
    assert!(!frame.contains("golem build"), "{frame}");
    assert!(frame.contains("Server ● running"), "{frame}");
    assert!(frame.contains("REPL ● running"), "{frame}");
    assert!(
        frame.contains("─(Server ● running · REPL ● running)─"),
        "{frame}"
    );
    assert!(frame.contains("[ Ops ]"), "{frame}");
}

#[test]
fn footer_session_status_click_reveals_then_toggles_server_and_repl() {
    let mut app = test_app();
    app.dev_primary = DevView::BuildDeploy;
    app.dev_focus = DevView::BuildDeploy;
    app.layout.dev_visible = [true, false, false];
    app.server.run.status = ServerStatus::Running;
    app.repl.run.status = ReplStatus::Running;
    render_app_text_at(&app, 120, 32);
    let server_status = snapshot_region(&app, RegionKind::DevSessionStatus(DevView::Server));

    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            server_status.x,
            server_status.y,
        ),
        None,
    );

    assert_eq!(app.active_workspace, Workspace::Dev);
    assert_eq!(app.dev_primary, DevView::BuildDeploy);
    assert_eq!(app.dev_focus, DevView::Server);
    assert!(app.dev_view_visible(DevView::Server));
    assert_eq!(app.mode, InteractionMode::Normal);

    render_app_text_at(&app, 120, 32);
    let server_status = snapshot_region(&app, RegionKind::DevSessionStatus(DevView::Server));
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            server_status.x,
            server_status.y,
        ),
        None,
    );

    assert!(!app.dev_view_visible(DevView::Server));
    assert_eq!(app.dev_focus, DevView::BuildDeploy);

    render_app_text_at(&app, 120, 32);
    let repl_status = snapshot_region(&app, RegionKind::DevSessionStatus(DevView::Repl));
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            repl_status.x,
            repl_status.y,
        ),
        None,
    );

    assert_eq!(app.dev_primary, DevView::BuildDeploy);
    assert_eq!(app.dev_focus, DevView::Repl);
    assert!(app.dev_view_visible(DevView::Repl));

    render_app_text_at(&app, 120, 32);
    let repl_status = snapshot_region(&app, RegionKind::DevSessionStatus(DevView::Repl));
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            repl_status.x,
            repl_status.y,
        ),
        None,
    );

    assert!(!app.dev_view_visible(DevView::Repl));
    assert_eq!(app.dev_focus, DevView::BuildDeploy);
}

#[test]
fn compact_footer_keeps_named_session_glyphs_before_omitting_the_cluster() {
    let mut app = test_app();
    app.server.run.status = ServerStatus::Running;
    app.repl.run.status = ReplStatus::Stopped;

    let compact = render_app_text_at(&app, 64, 18);
    assert!(compact.contains("Server ●"), "{compact}");
    assert!(compact.contains("REPL ○"), "{compact}");
    assert!(!compact.contains("Server ● running"), "{compact}");

    let narrow = render_app_text_at(&app, 32, 12);
    assert!(!narrow.contains("Server ●"), "{narrow}");
    assert!(!narrow.contains("REPL ○"), "{narrow}");
}

#[test]
fn clicking_ops_while_cli_input_is_active_returns_control_to_the_tui() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;
    app.dev_primary = DevView::BuildDeploy;
    app.dev_focus = DevView::BuildDeploy;
    app.layout.dev_visible = [true, false, false];
    app.command_run = Some(CommandRun::new(
        1,
        CommandKind::Build,
        vec!["build".to_string()],
        CommandOptions::default(),
        "sample-app:local".to_string(),
    ));
    app.mode.replace(InteractionMode::TerminalInput);
    render_app_text_at(&app, 120, 32);
    let ops = snapshot_region(&app, RegionKind::Workspace(Workspace::Ops));

    app.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), ops.x + 1, ops.y),
        None,
    );
    let frame = render_app_text_at(&app, 120, 32);

    assert_eq!(app.active_workspace, Workspace::Ops);
    assert_eq!(app.mode, InteractionMode::Normal);
    assert!(!frame.contains("TUI control"), "{frame}");
}

#[test]
fn tabs_show_idle_indicators_for_dev_and_ops() {
    let app = test_app();
    let frame = render_app_text(&app);
    let indicator_count = frame.chars().filter(|character| *character == '○').count();

    assert!(indicator_count >= 2, "{frame}");
}

#[test]
fn dashboard_omits_decorative_logo_background() {
    let app = test_app();
    let frame = render_app_text_at(&app, 160, 32);

    assert!(!frame.contains("⠻⣿⣿"), "{frame}");
    assert!(!frame.contains("⠺⢿⣷"), "{frame}");
}

#[test]
fn dashboard_body_keeps_single_left_rail_on_every_row() {
    let app = test_app();
    let backend = TestBackend::new(100, 24);
    let mut terminal = Terminal::new(backend).unwrap();

    terminal.draw(|frame| render(frame, &app)).unwrap();

    let buffer = terminal.backend().buffer();
    for y in 1..21 {
        let symbol = buffer.cell((0, y)).expect("missing cell").symbol();
        assert_eq!(symbol, "│", "missing rail at row {y}");
    }
}

#[test]
fn leader_hint_renders_navigation_groups() {
    let mut app = test_app();

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    let frame = render_app_text(&app);

    assert_eq!(app.mode, InteractionMode::Leader);
    assert!(frame.contains("Workspaces"), "{frame}");
    assert!(frame.contains("Views"), "{frame}");
    assert!(frame.contains("Layout"), "{frame}");
    assert!(frame.contains("Context"), "{frame}");
    assert!(frame.contains("Commands"), "{frame}");
    assert!(frame.contains("Jobs"), "{frame}");
}

#[test]
fn leader_shortcut_switches_ops_destinations() {
    let mut app = test_app();

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('v')));
    app.handle_key(key(KeyCode::Char('m')));
    let frame = render_app_text(&app);
    assert_eq!(app.ops.active_destination(), OpsDestination::Metrics);
    assert!(frame.contains("View  [Dashboard] Explore"), "{frame}");

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('v')));
    app.handle_key(key(KeyCode::Char('o')));
    let frame = render_app_text(&app);
    assert_eq!(app.ops.active_destination(), OpsDestination::Overview);
    assert!(frame.contains("[ Overview ]"), "{frame}");
}

#[test]
fn ops_tabs_are_stable_clickable_and_keep_the_active_tab_visible() {
    let mut app = test_app();
    let wide = render_app_text_at(&app, 140, 28);
    for label in [
        "Overview",
        "Agents",
        "Oplog",
        "Stream",
        "Metrics",
        "Deployments",
        "Configuration",
    ] {
        assert!(wide.contains(label), "missing {label}: {wide}");
    }

    app.ops.select_destination(OpsDestination::Configuration);
    let narrow = render_app_text_at(&app, 42, 20);
    assert!(narrow.contains("[ Configuration ]"), "{narrow}");
    assert!(narrow.contains('‹'), "{narrow}");

    app.ops.select_destination(OpsDestination::Overview);
    render_app_text_at(&app, 100, 24);
    let metrics = app
        .geometry
        .region(RegionKind::OpsTab(OpsDestination::Metrics))
        .expect("metrics tab");
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            metrics.x,
            metrics.y,
        ),
        None,
    );
    assert_eq!(app.ops.active_destination(), OpsDestination::Metrics);
}

#[test]
fn ops_breadcrumbs_render_route_depth_and_click_back_to_ancestors() {
    let mut app = test_app();
    let agent = AgentIdentity {
        component: "component".to_string(),
        agent_id: "Agent(\"breadcrumb-target\")".to_string(),
    };
    app.ops.open_agent(agent.clone());
    app.ops.open_ssh(agent);

    let frame = render_app_text_at(&app, 100, 24);
    assert!(
        frame.contains("Agents / Agent(\"breadcrumb-target\") / SSH"),
        "{frame}"
    );
    let agent_crumb = snapshot_region(
        &app,
        RegionKind::OpsBreadcrumb {
            destination: OpsDestination::Agents,
            depth: 1,
        },
    );
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            agent_crumb.x,
            agent_crumb.y,
        ),
        None,
    );
    assert!(matches!(app.ops.current_route(), OpsRoute::Agent(_)));

    render_app_text_at(&app, 100, 24);
    let root = snapshot_region(
        &app,
        RegionKind::OpsBreadcrumb {
            destination: OpsDestination::Agents,
            depth: 0,
        },
    );
    app.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), root.x, root.y),
        None,
    );
    assert_eq!(app.ops.current_route(), &OpsRoute::Root);
}

#[test]
fn alt_number_is_not_a_workspace_shortcut() {
    let mut app = test_app();

    app.handle_key(modified_key(KeyCode::Char('1'), KeyModifiers::ALT));

    assert_eq!(app.active_workspace, Workspace::Ops);
    assert_eq!(app.mode, InteractionMode::Normal);
}

#[test]
fn bare_workspace_number_starts_agent_find() {
    let mut app = test_app();
    app.handle_key(key(KeyCode::Char('2')));

    assert_eq!(app.active_workspace, Workspace::Ops);
    assert_eq!(app.dev_focus, DevView::Repl);
    assert_eq!(app.mode, InteractionMode::AgentFilter);
    assert_eq!(app.ops.agents.query, "2");
}

#[test]
fn opens_palette() {
    let mut app = test_app();

    app.handle_key(modified_key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    for character in "refresh".chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }
    let frame = render_app_text(&app);

    assert!(frame.contains("Commands"), "{frame}");
    assert!(frame.contains("Refresh Agents"), "{frame}");
}

#[test]
fn adaptive_data_popups_use_available_space_and_keep_margins() {
    assert_eq!(
        adaptive_data_popup_rect(Rect::new(0, 0, 100, 40), 36, 10),
        Rect::new(7, 3, 85, 34)
    );
    assert_eq!(
        adaptive_data_popup_rect(Rect::new(0, 0, 40, 12), 48, 10),
        Rect::new(1, 1, 38, 10)
    );
    assert_eq!(
        adaptive_data_popup_rect(Rect::new(0, 0, 1, 1), 48, 12),
        Rect::new(0, 0, 1, 1)
    );

    assert_eq!(
        centered_rect_fixed(52, 9, Rect::new(0, 0, 100, 40)),
        Rect::new(24, 15, 52, 9)
    );
}

#[test]
fn command_palette_size_stays_stable_while_filtering_and_uses_available_space() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;
    let terminal = Rect::new(0, 0, 140, 40);
    let all = palette_actions(PaletteScope::All, &app);
    let all_area = palette_popup_rect(terminal, &app);

    app.palette.query = "plan".to_string();
    let filtered_area = palette_popup_rect(terminal, &app);
    app.palette.query =
        "an intentionally very long query that still cannot resize the popup".to_string();
    app.palette.scope = PaletteScope::Context;
    let context_area = palette_popup_rect(terminal, &app);

    assert_eq!(filtered_area, all_area);
    assert_eq!(context_area, all_area);
    assert_eq!(
        all_area.height,
        ((all.len() + 9) as u16).min(terminal.height * 85 / 100)
    );
    assert!(all_area.width <= terminal.width * 85 / 100);
    assert!(all_area.height <= terminal.height * 85 / 100);
    assert_eq!(all_area.x, (terminal.width - all_area.width) / 2);
    assert_eq!(all_area.y, (terminal.height - all_area.height) / 2);

    let short = palette_popup_rect(Rect::new(0, 0, 100, 16), &app);
    assert_eq!(short.height, 13);

    let compact = palette_popup_rect(Rect::new(0, 0, 40, 12), &app);
    assert_eq!(compact, Rect::new(1, 1, 38, 10));

    let minimal = palette_popup_rect(Rect::new(0, 0, 1, 1), &app);
    assert_eq!(minimal, Rect::new(0, 0, 1, 1));
}

#[test]
fn palette_category_markers_are_distinct_single_cell_glyphs() {
    let visual = theme();
    for (category, glyph, color) in [
        (ActionCategory::GoTo, "→", visual.info),
        (ActionCategory::Run, "▶", visual.accent),
        (ActionCategory::View, "▦", visual.text_secondary),
        (ActionCategory::Explore, "⌕", visual.success),
        (ActionCategory::Tui, "•", visual.text_muted),
    ] {
        let marker = palette_category_marker(category, false, &visual);
        assert_eq!(marker.glyph, glyph);
        assert_eq!(UnicodeWidthStr::width(marker.glyph), 1);
        assert_eq!(marker.style.fg, Some(color));
    }
}

#[test]
fn palette_uses_five_intent_categories() {
    let visible_count = |category| {
        ACTIONS
            .iter()
            .filter(|action| action.palette_visible && action.category == category)
            .count()
    };

    assert_eq!(visible_count(ActionCategory::GoTo), 15);
    assert_eq!(visible_count(ActionCategory::Run), 13);
    assert_eq!(visible_count(ActionCategory::View), 7);
    assert_eq!(visible_count(ActionCategory::Explore), 12);
    assert_eq!(visible_count(ActionCategory::Tui), 2);
}

#[test]
fn visual_preferences_round_trip_without_operational_state() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("tui/preferences.json");
    let mut app = test_app();
    app.layout.dev_placement = layout::PanePlacement::Bottom;
    app.layout.dev_primary_ratio = 63;
    app.layout.dev_secondary_ratio = 41;
    app.layout
        .ops_panes_mut(layout::OpsLayoutId::Agents)
        .placement = layout::PanePlacement::Bottom;
    app.layout
        .ops_panes_mut(layout::OpsLayoutId::Agents)
        .primary_ratio = 57;
    app.ops
        .agents
        .table
        .set_column_visible(&AGENT_COLUMNS, "pending", true);
    let expected = TuiPreferences::from_state(&app.layout, &app.ops.agents.table);

    write_tui_preferences(&path, &expected).unwrap();
    let (loaded, error) = load_tui_preferences(&path);

    assert_eq!(loaded, Some(expected));
    assert!(error.is_none());
}

#[test]
fn review_session_restores_views_and_search_without_restarting_commands() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("session.json");
    let mut app = test_app();
    app.ops.agents.query = "ledger".to_string();
    app.ops.agents.query_scope = AgentQueryScope::AgentType;
    app.ops.agents.dataset_scope = AgentDatasetScope::Component("payments".to_string());
    app.ops.agents.mode = agents::AgentModeFilter::All;
    app.ops.open_oplog(OplogRoute {
        agents: vec![AgentIdentity {
            component: "payments".to_string(),
            agent_id: "ledger(alice)".to_string(),
        }],
        focus: None,
        from_unix_nanos: Some(1_700_000_000_000_000_000),
        to_unix_nanos: Some(1_700_000_060_000_000_000),
    });
    app.ops.oplog.query = "refund".to_string();
    app.ops.oplog.applied_query.text = "refund".to_string();
    app.ops.oplog.loaded_filter = "invoice".to_string();
    app.ops.oplog.input_kind = OplogInputKind::Server;
    app.ops.oplog.order = OplogOrder::Oldest;
    app.command_run = Some(CommandRun::new(
        1,
        CommandKind::Build,
        vec!["build".to_string()],
        CommandOptions::default(),
        "sample-app:local".to_string(),
    ));
    let mut file = session::SessionFile::open(path.clone(), &mut test_app()).unwrap();
    file.update(&app).unwrap();

    let mut restored = test_app();
    session::SessionFile::open(path.clone(), &mut restored).unwrap();
    assert!(render_app_text(&restored).contains("Oplog"));
    assert_eq!(restored.ops.current_oplog(), app.ops.current_oplog());
    assert_eq!(restored.ops.agents.query, "ledger");
    assert_eq!(restored.ops.agents.query_scope, AgentQueryScope::AgentType);
    assert_eq!(
        restored.ops.agents.dataset_scope,
        app.ops.agents.dataset_scope
    );
    assert_eq!(restored.ops.agents.mode, agents::AgentModeFilter::All);
    assert_eq!(restored.ops.oplog.query, "refund");
    assert_eq!(restored.ops.oplog.applied_query.text, "refund");
    assert_eq!(restored.ops.oplog.loaded_filter, "invoice");
    assert_eq!(restored.ops.oplog.input_kind, OplogInputKind::Server);
    assert_eq!(restored.ops.oplog.order, OplogOrder::Oldest);
    assert!(restored.command_run.is_none());
    assert!(restored.repl.run.runtime.is_none());
    assert!(restored.server.run.runtime.is_none());

    let mut other = test_app();
    other.selected_target.context.environment = "production".to_string();
    session::SessionFile::open(path, &mut other).unwrap();
    assert!(other.ops.agents.query.is_empty());
    assert!(other.ops.current_oplog().is_none());
}

#[test]
fn review_reload_refuses_starting_sessions_and_accepts_idle_views() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("session.json");
    let request = session::SessionFile::request_path(&path);
    let mut app = test_app();
    let mut file = session::SessionFile::open(path, &mut app).unwrap();
    app.server.run.status = ServerStatus::Starting;
    fs::write(&request, "reload").unwrap();
    assert!(!file.take_reload_request(&app).unwrap());
    assert!(!request.exists());

    app.server.run.status = ServerStatus::Stopped;
    app.ops.ssh.status = SshStatus::Connecting;
    fs::write(&request, "reload").unwrap();
    assert!(!file.take_reload_request(&app).unwrap());

    app.ops.ssh.status = SshStatus::Disconnected;
    fs::write(&request, "reload").unwrap();
    assert!(file.take_reload_request(&app).unwrap());
    assert!(!request.exists());
    assert!(!file.take_reload_request(&app).unwrap());
}

#[test]
fn unsupported_preferences_version_is_not_applied() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("preferences.json");
    let app = test_app();
    let mut preferences = TuiPreferences::from_state(&app.layout, &app.ops.agents.table);
    preferences.version = 999;
    fs::write(&path, serde_json::to_vec(&preferences).unwrap()).unwrap();

    let (loaded, error) = load_tui_preferences(&path);

    assert!(loaded.is_none());
    assert!(error.is_some_and(|error| error.contains("unsupported")));
}

#[test]
fn action_registry_has_unique_ids() {
    let mut ids = HashSet::new();

    for action in ACTIONS {
        assert!(
            ids.insert(action.id),
            "duplicate action id: {:?}",
            action.id
        );
    }
}

#[test]
fn action_metadata_captures_path_risk_and_execution() {
    let clean = *action(ActionId::Clean);
    assert_eq!(clean.leader_path(), Some("ctrl+x a"));
    assert_eq!(clean.risk(), ActionRisk::Destructive);
    assert_eq!(clean.execution_kind, ActionExecution::NestedCli);

    let refresh = *action(ActionId::RefreshAgents);
    assert_eq!(refresh.risk(), ActionRisk::ReadOnly);
    assert_eq!(refresh.execution_kind, ActionExecution::Direct);
}

#[test]
fn remote_dev_mutations_are_discoverable_but_unavailable() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;
    app.selected_target.context.uses_local_server = false;

    assert_eq!(
        app.action_availability(action(ActionId::Build)),
        ActionAvailability::Unavailable("remote Dev mutations are not enabled in this slice")
    );
    assert!(
        filtered_actions("build", PaletteScope::All, &app)
            .iter()
            .any(|action| action.id == ActionId::Build)
    );
}

#[test]
fn action_shortcuts_use_lowercase_notation() {
    for action in ACTIONS {
        if let Some(shortcut) = action.shortcut {
            assert_eq!(
                shortcut,
                shortcut.to_lowercase(),
                "shortcut should use lowercase notation: {shortcut}"
            );
        }
    }
}

#[test]
fn action_shortcuts_never_use_bare_printable_keys() {
    for action in ACTIONS {
        if let Some(shortcut) = action.shortcut {
            assert!(
                shortcut.contains("ctrl+") || shortcut.contains("alt+"),
                "shortcut must include a modifier: {shortcut}"
            );
        }
    }
}

#[test]
fn refresh_agents_action_metadata_is_direct() {
    let app = test_app();
    assert_eq!(
        action(ActionId::RefreshAgents).execution_kind,
        ActionExecution::Direct
    );
    assert!(
        filtered_actions("direct", PaletteScope::All, &app)
            .iter()
            .all(|action| action.id != ActionId::RefreshAgents)
    );
    assert!(
        filtered_actions("refresh", PaletteScope::All, &app)
            .iter()
            .any(|action| action.id == ActionId::RefreshAgents)
    );
}

#[test]
fn palette_uses_visible_actions_and_category_search() {
    let app = test_app();
    assert!(
        filtered_actions("", PaletteScope::All, &app)
            .iter()
            .all(|action| action.palette_visible)
    );
    assert!(
        filtered_actions("", PaletteScope::All, &app)
            .iter()
            .all(|action| action.id != ActionId::OpenPalette)
    );

    let explore_actions = filtered_actions("explore", PaletteScope::All, &app);
    assert!(
        explore_actions
            .iter()
            .any(|action| action.id == ActionId::RefreshAgents),
        "{explore_actions:?}"
    );

    let go_to_actions = ranked_palette_actions("go to", PaletteScope::All, &app);
    assert!(!go_to_actions.is_empty());
    assert!(go_to_actions.iter().all(|matched| {
        matched.action.category == ActionCategory::GoTo && matched.category_matched
    }));

    assert!(
        filtered_actions("sample-app/local/local", PaletteScope::All, &app).is_empty(),
        "dynamic targets must not affect palette matching"
    );
    assert!(filtered_actions("read-only", PaletteScope::All, &app).is_empty());
    assert!(filtered_actions("interface", PaletteScope::All, &app).is_empty());
}

#[test]
fn all_palette_scope_combines_global_and_current_workspace_actions() {
    let mut app = test_app();
    app.active_workspace = Workspace::Ops;
    let ops_all = palette_actions(PaletteScope::All, &app);
    let ops_context = palette_actions(PaletteScope::Context, &app);

    assert!(
        ops_context
            .iter()
            .all(|context| ops_all.iter().any(|action| action.id == context.id))
    );
    assert!(
        ops_all
            .iter()
            .any(|action| action.id == ActionId::RefreshAgents)
    );
    assert!(
        ops_all
            .iter()
            .any(|action| action.id == ActionId::SelectDevServer)
    );
    assert!(ops_all.iter().any(|action| action.id == ActionId::ShowHelp));
    assert!(
        ops_context
            .iter()
            .any(|action| action.id == ActionId::SelectOpsAgents)
    );
    assert!(
        ops_context
            .iter()
            .all(|action| action.id != ActionId::ShowHelp)
    );
    assert!(
        ops_all
            .iter()
            .all(|action| action.id != ActionId::ToggleServerView)
    );
    assert!(ops_all.iter().all(|action| action.id != ActionId::Build));

    app.active_workspace = Workspace::Dev;
    let dev_all = palette_actions(PaletteScope::All, &app);
    assert!(
        dev_all
            .iter()
            .any(|action| action.id == ActionId::ToggleServerView)
    );
    assert!(
        dev_all
            .iter()
            .any(|action| action.id == ActionId::SelectOpsAgents)
    );
    assert!(
        dev_all
            .iter()
            .all(|action| action.id != ActionId::RefreshAgents)
    );

    let dev_context = palette_actions(PaletteScope::Context, &app);
    assert!(
        dev_context
            .iter()
            .any(|action| action.id == ActionId::SelectDevServer)
    );
    assert!(
        dev_context
            .iter()
            .all(|action| action.id != ActionId::SelectOpsAgents)
    );
    assert!(
        dev_context
            .iter()
            .all(|action| action.id != ActionId::ShowHelp)
    );
}

#[test]
fn empty_palette_groups_actions_by_intent_category() {
    let app = test_app();
    let matches = ranked_palette_actions("", PaletteScope::All, &app);

    assert!(
        matches
            .windows(2)
            .all(|pair| { pair[0].action.category.order() <= pair[1].action.category.order() })
    );
}

#[test]
fn palette_prefers_structured_matches_before_bounded_label_fallback() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;
    let plan = ranked_palette_actions("plan", PaletteScope::All, &app);

    assert_eq!(plan.len(), 1, "{plan:?}");
    assert_eq!(plan[0].action.id, ActionId::Plan);
    assert_eq!(plan[0].rank, 0);

    let typo = ranked_palette_actions("pln", PaletteScope::All, &app);
    assert!(!typo.is_empty(), "{typo:?}");
    assert_eq!(typo[0].action.id, ActionId::Plan);
    assert!(typo.iter().all(|matched| matched.rank == 5));
    assert!(typo.len() <= PALETTE_FUZZY_RESULT_LIMIT);
}

#[test]
fn palette_tokens_can_match_across_visible_fields() {
    let app = test_app();
    let matches = filtered_actions("explore agent", PaletteScope::All, &app);

    assert!(
        matches
            .iter()
            .any(|action| action.id == ActionId::RefreshAgents),
        "{matches:?}"
    );
}

#[test]
fn footer_exposes_only_the_shared_shell_shortcuts() {
    let app = test_app();
    let footer = render_app_text_at(&app, 120, 30);

    assert!(footer.contains("ctrl+x Menu"), "{footer}");
    assert!(footer.contains("ctrl+p Commands"), "{footer}");
    assert!(footer.contains("ctrl+h Help"), "{footer}");
    assert!(!footer.contains("ctrl+x b"), "{footer}");
}

#[test]
fn layout_footer_shows_only_controls_for_the_active_workspace() {
    let mut app = test_app();
    app.mode.replace(InteractionMode::Layout);

    let ops = render_app_text_at(&app, 180, 30);
    assert!(ops.contains("d Toggle Details"), "{ops}");
    assert!(!ops.contains("b / s / r Toggle views"), "{ops}");
    assert!(!ops.contains("m Make main"), "{ops}");

    app.active_workspace = Workspace::Dev;
    let dev = render_app_text_at(&app, 180, 30);
    assert!(dev.contains("b / s / r Toggle views"), "{dev}");
    assert!(dev.contains("m Make main"), "{dev}");
    assert!(!dev.contains("d Toggle Details"), "{dev}");
}

#[test]
fn resized_production_footer_shows_palette_shortcut_once() {
    let app = test_app();

    for width in [48, 72, 100, 140] {
        let frame = render_app_text_at(&app, width, 24);
        assert_eq!(
            frame.matches("ctrl+p").count(),
            1,
            "duplicate palette shortcut at width {width}:\n{frame}"
        );
    }
}

#[test]
fn leader_hints_use_registered_actions() {
    let mut app = test_app();
    let driver = TuiTestDriver::new(120, 32);

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    driver.assert_visible(&app, "Context");
    driver.assert_visible(&app, "Commands");

    app.handle_key(key(KeyCode::Char('a')));
    let labels = app
        .filtered_actions()
        .into_iter()
        .map(|action| action.label)
        .collect::<HashSet<_>>();
    for label in [
        "Toggle Agent Auto Refresh",
        "Cycle Agent Mode",
        "Configure Agent Columns",
    ] {
        assert!(labels.contains(label), "expected registered `{label}`");
    }
}

#[test]
fn leader_opens_context_picker() {
    let mut app = test_app();

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('e')));

    assert_eq!(app.mode, InteractionMode::ContextPicker);
    let frame = render_app_text(&app);
    assert!(frame.contains("Switch Context"), "{frame}");
    assert!(frame.contains("sample-app/local"), "{frame}");
    assert!(frame.contains("current"), "{frame}");
}

#[test]
fn context_picker_groups_and_indents_targets() {
    let mut app = test_app();
    app.context_switcher = ContextSwitcherState::new(vec![
        test_server_context_target("server:profile:prod", "Profile prod", "configured profile"),
        test_manifest_context_target("prod"),
        test_current_context_target(),
    ]);

    app.open_context_picker();
    let frame = render_app_text_at(&app, 140, 32);

    assert!(frame.contains("Manifest Environments"), "{frame}");
    assert!(frame.contains("Servers"), "{frame}");
    assert!(!frame.contains("┃   Current"), "{frame}");
    assert!(frame.contains("▌ sample-app/local"), "{frame}");
    assert!(frame.contains("current"), "{frame}");
    assert!(!frame.contains("[manifest"), "{frame}");
    assert!(frame.contains("sample-app/prod"), "{frame}");
    assert!(frame.contains("Profile prod"), "{frame}");
    assert!(frame.contains("profile"), "{frame}");
}

#[test]
fn selecting_current_context_is_noop() {
    let mut app = test_app();
    app.context_switcher.last_error = Some("transient".to_string());

    app.open_context_picker();
    app.handle_key(key(KeyCode::Enter));

    assert_eq!(app.mode, InteractionMode::ContextPicker);
    assert!(app.context_switcher.last_error.is_none());
    assert!(!app.context_switcher.switch_running);
    assert!(!app.context_switcher.environment_list_running);
    assert!(app.context_switcher.pending_action.is_none());
}

#[test]
fn context_picker_navigation_ignores_group_headers() {
    let mut app = test_app();
    app.context_switcher = ContextSwitcherState::new(vec![
        test_current_context_target(),
        test_manifest_context_target("prod"),
        test_server_context_target("server:builtin:cloud", "Built-in cloud server", "cloud"),
    ]);

    app.open_context_picker();
    app.handle_key(key(KeyCode::Down));

    assert_eq!(app.context_switcher.selected, 1);
    let frame = render_app_text_at(&app, 140, 32);
    assert!(frame.contains("▌ sample-app/prod"), "{frame}");
}

#[test]
async fn tui_context_info_does_not_log_selected_context() {
    let fixture = test_launch_with_manifest().await;
    let log_context = LogContext::captured();

    log_context
        .scope(async {
            let _ = TuiContextInfo::from_context(fixture.launch.initial_context.as_ref());
        })
        .await;

    assert!(log_context.take_buffered_lines().is_empty());
}

#[test]
async fn tui_context_creation_preserves_captured_log_output() {
    let fixture = test_launch_with_manifest().await;
    let global_flags = fixture.launch.base_flags.clone();
    let log_context = LogContext::captured();

    let context = log_context
        .scope(async {
            Context::new(global_flags, Some(Output::Captured))
                .await
                .expect("context")
        })
        .await;
    log_context
        .scope(async {
            let _ = context.manifest_environment();
            logln("captured marker");
        })
        .await;

    let logs = log_context.take_buffered_lines().join("\n");
    assert!(logs.contains("captured marker"), "{logs}");
}

#[test]
async fn context_targets_dedup_builtin_servers_and_keep_custom_sources() {
    let fixture = test_launch_with_manifest().await;

    let targets = context_targets_from_launch(&fixture.launch).expect("context targets");
    let keys = targets
        .iter()
        .map(|target| target.key.as_str())
        .collect::<Vec<_>>();

    assert_eq!(
        keys.iter()
            .filter(|key| **key == "server:builtin:local")
            .count(),
        1
    );
    assert_eq!(
        keys.iter()
            .filter(|key| **key == "server:builtin:cloud")
            .count(),
        1
    );
    assert!(!keys.contains(&"server:profile:local"));
    assert!(!keys.contains(&"server:profile:cloud"));
    assert!(keys.contains(&"server:profile:prod"));
    assert!(
        !keys
            .iter()
            .any(|key| key.starts_with("server:manifest:local:"))
    );
    assert!(
        !keys
            .iter()
            .any(|key| key.starts_with("server:manifest:cloud:"))
    );
    assert!(
        !keys
            .iter()
            .any(|key| key.starts_with("server:manifest:implicit:"))
    );
    assert!(
        keys.iter()
            .any(|key| key.starts_with("server:manifest:custom:http://localhost:9881"))
    );
    assert!(keys.contains(&"manifest:local"));
    assert!(keys.contains(&"manifest:cloud"));
    assert!(keys.contains(&"manifest:implicit"));
    assert!(keys.contains(&"manifest:custom"));
}

#[test]
fn context_environment_loading_renders_blocking_modal() {
    let mut app = test_app();
    app.open_context_picker();
    app.context_switcher.environment_list_running = true;
    app.context_switcher.environment_list_spinner_frame = 2;

    let frame = render_app_text_at(&app, 100, 30);

    assert!(frame.contains("Loading app environments"), "{frame}");
    assert!(frame.contains("esc Cancel"), "{frame}");
    assert!(frame.contains("ctrl+q Quit"), "{frame}");
    assert!(frame.contains("| Loading app environments"), "{frame}");
}

#[test]
fn context_environment_loading_ignores_selection_input() {
    let mut app = test_app();
    app.context_switcher = ContextSwitcherState::new(vec![
        test_current_context_target(),
        test_manifest_context_target("prod"),
    ]);
    app.open_context_picker();
    app.context_switcher.environment_list_running = true;

    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));

    assert_eq!(app.context_switcher.selected, 0);
    assert!(app.context_switcher.environment_list_running);
    assert!(app.context_switcher.pending_action.is_none());
    assert!(!app.context_switcher.switch_running);
}

#[test]
fn context_environment_loading_cancel_ignores_stale_result() {
    let mut app = test_app();
    app.open_context_picker();
    app.context_switcher.environment_list_running = true;
    app.context_switcher.generation = 7;
    app.context_switcher.pending_key = Some("server:builtin:cloud".to_string());

    app.handle_key(key(KeyCode::Esc));

    assert!(!app.context_switcher.environment_list_running);
    assert_eq!(app.context_switcher.generation, 8);
    assert!(app.context_switcher.pending_key.is_none());
    assert_eq!(app.context_switcher.mode, ContextPickerStep::Targets);

    app.finish_context_environment_list(
        7,
        "server:builtin:cloud".to_string(),
        TuiContextTaskResult::new(TuiContextId::new(1), Ok(Vec::new()), Vec::new()),
    );

    assert!(app.context_switcher.app_environments.is_empty());
    assert_eq!(app.context_switcher.mode, ContextPickerStep::Targets);
}

#[test]
fn context_environment_loading_ctrl_q_quits() {
    let mut app = test_app();
    app.open_context_picker();
    app.context_switcher.environment_list_running = true;

    app.handle_key(modified_key(KeyCode::Char('q'), KeyModifiers::CONTROL));

    assert!(app.should_quit);
}

#[test]
fn active_work_quit_defaults_to_return_and_requires_explicit_force() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;
    app.dev_primary = DevView::BuildDeploy;
    app.dev_focus = DevView::BuildDeploy;
    app.start_command(CommandKind::Build, None);

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(modified_key(KeyCode::Char('q'), KeyModifiers::CONTROL));

    assert_eq!(app.mode, InteractionMode::QuitBlocked);
    assert_eq!(app.quit_choice, QuitChoice::Return);
    assert!(!app.should_quit);
    let frame = render_app_text_at(&app, 100, 24);
    assert!(
        frame
            .lines()
            .any(|line| line.contains("Return") && line.contains("Force quit")),
        "{frame}"
    );

    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.quit_choice, QuitChoice::ForceQuit);
    app.handle_key(key(KeyCode::Enter));
    assert!(app.should_quit);
}

#[test]
fn nested_terminal_keeps_all_keys_except_ctrl_x() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;
    app.dev_primary = DevView::BuildDeploy;
    app.dev_focus = DevView::BuildDeploy;
    app.start_command(CommandKind::Build, None);

    app.handle_key(key(KeyCode::Tab));
    app.handle_key(modified_key(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert_eq!(app.mode, InteractionMode::TerminalInput);
    assert_eq!(
        app.command_run.as_ref().map(|run| run.status),
        Some(CommandStatus::Running)
    );

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert_eq!(app.mode, InteractionMode::Normal);
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.mode, InteractionMode::TerminalInput);
}

#[test]
fn context_picker_rows_include_targets_and_app_environments() {
    let mut state = ContextSwitcherState::new(vec![
        test_current_context_target(),
        test_server_context_target(
            "server:profile:prod",
            "Profile production with long descriptive name",
            "https://very-long-production-worker-service.internal.example.com:9443",
        ),
    ]);
    let rows = context_picker_rows(&state);
    assert!(rows.iter().any(|row| matches!(row,
        ContextPickerRenderRow::Item { label, .. } if label.contains("production")
    )));

    state.show_app_environments(
        "server:profile:prod".to_string(),
        vec![TuiAppEnvironmentTarget {
            label: "large-application/prod".to_string(),
            detail: "deployment r42 v2026.07.01-production-release".to_string(),
            server_identity: ServerIdentity::Named("profile:prod".to_string()),
            server_label: "Profile production with long descriptive name".to_string(),
            server_flags: GolemCliGlobalFlags::default(),
            environment_reference: None,
            app: Some("large-application".to_string()),
            environment: Some("prod".to_string()),
            dev_eligible: false,
            error: None,
            is_current: false,
        }],
    );
    let rows = context_picker_rows(&state);
    assert!(rows.iter().any(|row| matches!(row,
        ContextPickerRenderRow::Item { label, .. } if label == "large-application/prod"
    )));
}

#[test]
fn context_picker_truncates_long_details_on_narrow_terminals() {
    let mut app = test_app();
    app.context_switcher = ContextSwitcherState::new(vec![
        test_current_context_target(),
        test_server_context_target(
            "server:profile:prod",
            "Profile production",
            "https://very-long-production-worker-service.internal.example.com:9443",
        ),
    ]);

    app.open_context_picker();
    let frame = render_app_text_at(&app, 80, 24);

    assert!(frame.contains("https://very-long"), "{frame}");
    assert!(frame.contains("..."), "{frame}");
    assert!(!frame.contains("internal.example.com:9443"), "{frame}");
}

#[test]
fn context_picker_selection_confirms_while_command_runs() {
    let mut app = test_app();
    app.command_run = Some(CommandRun::new(
        1,
        CommandKind::Build,
        vec!["build".to_string()],
        CommandOptions::default(),
        "sample-app:local".to_string(),
    ));
    let (tx, _rx) = test_event_channel();

    app.open_context_picker();
    app.context_switcher
        .targets
        .push(test_manifest_context_target("prod"));
    app.context_switcher.show_targets();
    app.handle_key(key(KeyCode::Down));
    app.handle_key_with_events(key(KeyCode::Enter), Some(&tx));

    assert_eq!(app.mode, InteractionMode::ContextSwitchConfirm);
    assert!(app.context_switcher.pending_action.is_some());
    assert!(app.context_switcher.last_error.is_none());
    assert!(!app.context_switcher.switch_running);

    let frame = render_app_text(&app);
    assert_eq!(
        frame
            .matches("Switching context will stop context-bound work")
            .count(),
        1
    );
}

#[test]
fn context_switch_confirmation_requests_graceful_command_stop() {
    let mut app = test_app();
    app.command_run = Some(CommandRun::new(
        1,
        CommandKind::Build,
        vec!["build".to_string()],
        CommandOptions::default(),
        "sample-app:local".to_string(),
    ));
    let (tx, _rx) = test_event_channel();

    app.open_context_picker();
    app.context_switcher
        .targets
        .push(test_manifest_context_target("prod"));
    app.context_switcher.show_targets();
    app.handle_key(key(KeyCode::Down));
    app.handle_key_with_events(key(KeyCode::Enter), Some(&tx));
    app.handle_key_with_events(key(KeyCode::Enter), Some(&tx));

    assert_eq!(
        app.command_run.as_ref().map(|run| run.status),
        Some(CommandStatus::Cancelling)
    );
    assert!(app.context_switcher.waiting_for_dev_stop);
}

#[test]
fn context_switch_confirmation_stops_a_server_bound_to_another_target() {
    let mut app = test_app();
    app.command_run = Some(CommandRun::new(
        1,
        CommandKind::Build,
        vec!["build".to_string()],
        CommandOptions::default(),
        "sample-app:local".to_string(),
    ));
    app.server.run.status = ServerStatus::Running;
    let (tx, _rx) = test_event_channel();

    app.open_context_picker();
    app.context_switcher
        .targets
        .push(test_manifest_context_target("prod"));
    app.context_switcher.show_targets();
    app.handle_key(key(KeyCode::Down));
    app.handle_key_with_events(key(KeyCode::Enter), Some(&tx));
    app.handle_key_with_events(key(KeyCode::Enter), Some(&tx));

    assert_eq!(
        app.command_run.as_ref().map(|run| run.status),
        Some(CommandStatus::Cancelling)
    );
    assert_eq!(app.server.run.status, ServerStatus::Stopping);
    assert!(app.context_switcher.waiting_for_dev_stop);
}

#[test]
fn context_switch_confirmation_can_force_stop_a_different_server_after_five_seconds() {
    let mut app = test_app();
    app.server.run.status = ServerStatus::Running;
    app.server.run.server_identity = Some(ServerIdentity::Local);
    let (tx, _rx) = test_event_channel();

    app.open_context_picker();
    app.context_switcher
        .targets
        .push(test_manifest_context_target("prod"));
    app.context_switcher.show_targets();
    app.handle_key(key(KeyCode::Down));
    app.handle_key_with_events(key(KeyCode::Enter), Some(&tx));
    app.handle_key_with_events(key(KeyCode::Enter), Some(&tx));

    assert_eq!(app.server.run.status, ServerStatus::Stopping);
    app.server.run.stop_requested_at = Some(Instant::now() - std::time::Duration::from_secs(5));
    app.handle_key_with_events(key(KeyCode::Enter), Some(&tx));

    assert_eq!(app.server.run.status, ServerStatus::Stopped);
    assert!(!app.context_switcher.waiting_for_dev_stop);
    assert!(app.context_switcher.pending_action.is_none());
}

#[test]
fn context_switch_auto_closes_ops_refresh_without_confirmation() {
    let mut app = test_app();
    app.context_switcher = ContextSwitcherState::new(vec![
        test_current_context_target(),
        test_manifest_context_target("prod"),
    ]);
    app.ops.agents.refresh_running = true;
    app.ops.agents.refresh_generation = 7;

    app.open_context_picker();
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));

    assert!(!app.ops.agents.refresh_running);
    assert_eq!(app.ops.agents.refresh_generation, 8);
    assert_ne!(app.mode, InteractionMode::ContextSwitchConfirm);
    assert!(app.context_switcher.pending_action.is_none());
}

#[test]
fn auth_prompt_events_track_suspended_auth_state() {
    let mut app = test_app();
    let (tx, _rx) = test_event_channel();
    let url = "https://auth.example.test/login".to_string();

    app.handle_event(
        TuiEvent::AuthPromptStarted {
            url: url.clone(),
            ready: dropped_auth_prompt_ready(),
        },
        &tx,
    );

    assert_eq!(
        app.auth_prompt.as_ref().map(|prompt| prompt.url.as_str()),
        Some(url.as_str())
    );
    let text = tui_auth_prompt_text(&url);
    assert!(text.contains("Authenticate with GitHub"), "{text}");
    assert!(text.contains(&url), "{text}");

    app.handle_event(TuiEvent::AuthPromptFinished, &tx);

    assert!(app.auth_prompt.is_none());
}

#[test]
fn non_local_context_does_not_expose_server_shortcut() {
    let mut app = test_app();
    app.selected_target.context.uses_local_server = false;
    app.selected_target.context.dev_eligible = false;

    assert_eq!(
        app.action_availability(action(ActionId::StartServer)),
        ActionAvailability::Unavailable("requires an available local server target")
    );

    app.handle_key(key(KeyCode::Char('s')));

    assert_eq!(app.server.run.status, ServerStatus::Stopped);
    assert_eq!(app.active_workspace, Workspace::Ops);
}

#[test]
fn context_picker_requires_confirmation_for_a_different_server() {
    let mut app = test_app();
    app.context_switcher = ContextSwitcherState::new(vec![
        test_current_context_target(),
        test_manifest_context_target("prod"),
    ]);
    app.server.run.status = ServerStatus::Running;

    app.open_context_picker();
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));

    assert_eq!(app.mode, InteractionMode::ContextSwitchConfirm);
    assert_eq!(app.server.run.status, ServerStatus::Running);
    assert!(app.context_switcher.pending_action.is_some());
    let frame = render_app_text(&app);
    assert!(frame.contains("server"), "{frame}");
}

#[test]
fn context_picker_keeps_a_server_bound_to_the_same_target() {
    let mut app = test_app();
    let mut other_local = test_manifest_context_target("other-local");
    other_local.server_identity = ServerIdentity::Local;
    other_local.detail = "server: local".to_string();
    app.context_switcher =
        ContextSwitcherState::new(vec![test_current_context_target(), other_local]);
    app.server.run.status = ServerStatus::Running;

    app.open_context_picker();
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));

    assert_ne!(app.mode, InteractionMode::ContextSwitchConfirm);
    assert_eq!(app.server.run.status, ServerStatus::Running);
    assert!(app.context_switcher.pending_action.is_none());
}

#[test]
fn app_environment_details_map_to_picker_targets() {
    let app = test_app();
    let server_target = TuiContextTarget {
        key: "server:local".to_string(),
        server_identity: ServerIdentity::Local,
        label: "Built-in local server".to_string(),
        detail: "local".to_string(),
        kind: TuiContextTargetKind::ServerTarget {
            source: TuiServerTargetSource::Builtin,
        },
        global_flags: GolemCliGlobalFlags::default(),
        error: None,
        is_current: false,
    };

    let targets = app_environment_targets_from_details(
        &server_target,
        vec![sample_environment_with_details("sample-app", "local")],
        &app.selected_target.context,
        &app.selected_target.server_identity,
    );

    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].label, "sample-app/local");
    assert!(targets[0].dev_eligible);
    assert!(targets[0].is_current);
    assert!(matches!(
        targets[0].environment_reference,
        Some(EnvironmentReference::ApplicationEnvironment { .. })
    ));
}

#[test]
fn context_markers_follow_application_environment_and_server() {
    let mut app = test_app();
    let local = test_current_context_target();
    let mut cloud = test_current_context_target();
    cloud.key = "manifest:local:cloud".to_string();
    cloud.server_identity = ServerIdentity::Named("cloud".to_string());
    cloud.detail = "server: cloud".to_string();
    cloud.is_current = false;
    app.context_switcher.targets = vec![local, cloud];
    app.context_switcher.app_environments = vec![
        TuiAppEnvironmentTarget {
            label: "sample-app/local".to_string(),
            detail: "local".to_string(),
            server_identity: ServerIdentity::Local,
            server_label: "Built-in local server".to_string(),
            server_flags: GolemCliGlobalFlags::default(),
            environment_reference: None,
            app: Some("sample-app".to_string()),
            environment: Some("local".to_string()),
            dev_eligible: true,
            error: None,
            is_current: true,
        },
        TuiAppEnvironmentTarget {
            label: "sample-app/local".to_string(),
            detail: "cloud".to_string(),
            server_identity: ServerIdentity::Named("cloud".to_string()),
            server_label: "Built-in cloud server".to_string(),
            server_flags: GolemCliGlobalFlags::default(),
            environment_reference: None,
            app: Some("sample-app".to_string()),
            environment: Some("local".to_string()),
            dev_eligible: false,
            error: None,
            is_current: false,
        },
    ];

    app.selected_target.context.server = "cloud".to_string();
    app.selected_target.context.uses_local_server = false;
    app.selected_target.server_identity = ServerIdentity::Named("cloud".to_string());
    app.refresh_context_target_markers();

    assert!(!app.context_switcher.targets[0].is_current);
    assert!(app.context_switcher.targets[1].is_current);
    assert!(!app.context_switcher.app_environments[0].is_current);
    assert!(app.context_switcher.app_environments[1].is_current);
    assert_eq!(
        app_environment_marker(&app.context_switcher.app_environments[1]).as_deref(),
        Some("current")
    );
}

#[test]
fn ops_only_context_disables_dev_actions() {
    let mut app = test_app();
    app.selected_target.context.dev_eligible = false;

    assert_eq!(
        app.action_availability(action(ActionId::Build)),
        ActionAvailability::Unavailable("requires a manifest-backed application")
    );

    app.handle_key(key(KeyCode::Char('b')));

    assert_eq!(app.active_workspace, Workspace::Ops);
    assert!(app.command_run.is_none());
}

#[test]
fn context_picker_escape_returns_from_app_environments_to_targets() {
    let mut app = test_app();
    app.open_context_picker();
    app.context_switcher.show_app_environments(
        "current".to_string(),
        vec![TuiAppEnvironmentTarget {
            label: "sample-app/local".to_string(),
            detail: "deployment r1 v1".to_string(),
            server_identity: ServerIdentity::Local,
            server_label: "Current launch context".to_string(),
            server_flags: GolemCliGlobalFlags::default(),
            environment_reference: None,
            app: Some("sample-app".to_string()),
            environment: Some("local".to_string()),
            dev_eligible: true,
            error: None,
            is_current: true,
        }],
    );

    app.handle_key(key(KeyCode::Esc));

    assert_eq!(app.mode, InteractionMode::ContextPicker);
    assert_eq!(app.context_switcher.mode, ContextPickerStep::Targets);
}

#[test]
fn selected_context_args_prefix_nested_cli_specs() {
    let mut app = test_app();
    app.selected_target.cli_args = vec![
        "--config-dir".to_string(),
        "/tmp/golem-config".to_string(),
        "--local".to_string(),
    ];

    let spec = app
        .command_spec(vec!["agent".to_string(), "list".to_string()])
        .expect("spec");

    assert_eq!(
        spec.args,
        vec![
            "--config-dir",
            "/tmp/golem-config",
            "--local",
            "agent",
            "list"
        ]
    );
}

#[test]
fn local_server_spec_uses_launch_scoped_args_not_selected_context_args() {
    let mut app = test_app();
    app.selected_target.cli_args = vec![
        "--config-dir".to_string(),
        "/tmp/selected-config".to_string(),
        "--cloud".to_string(),
    ];
    app.server.cli_args = vec![
        "--config-dir".to_string(),
        "/tmp/launch-config".to_string(),
        "--app-manifest-path".to_string(),
        "/tmp/app/golem.yaml".to_string(),
    ];

    let spec = app
        .server_spec(vec!["server".to_string(), "run".to_string()])
        .expect("spec");

    assert_eq!(
        spec.args,
        vec![
            "--config-dir",
            "/tmp/launch-config",
            "--app-manifest-path",
            "/tmp/app/golem.yaml",
            "server",
            "run"
        ]
    );
}

#[test]
fn agent_filter_defaults_to_case_insensitive_agent_id_substrings() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();

    assert_eq!(app.ops.agents.query_scope, AgentQueryScope::AgentId);
    app.mode.replace(InteractionMode::AgentFilter);
    for character in "CART".chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }
    assert_eq!(
        app.filtered_agents()
            .iter()
            .map(|agent| agent.agent_id.as_str())
            .collect::<Vec<_>>(),
        vec!["cart-1", "cart-2"]
    );

    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.ops.agents.selected, 1);
    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.ops.agents.selected, 0);
}

#[test]
fn agent_key_search_keeps_uuid_identity_and_excludes_unkeyed_agents() {
    let mut app = test_app();
    let mut keyed = sample_agent_metadata_view("cart", "CartAgent(\"Alice\")", AgentStatus::Idle);
    keyed.agent_id = golem_common::model::AgentId::from_parts(7, 1);
    let mut unkeyed = keyed.clone();
    unkeyed.agent_id = golem_common::model::AgentId::from_parts(7, 2);
    unkeyed.agent_key = None;
    unkeyed.origin = golem_common::model::agent::AgentOrigin::Created;
    let mut other = keyed.clone();
    other.agent_id = golem_common::model::AgentId::from_parts(7, 3);
    other.agent_key = Some("CartAgent(\"Bob\")".to_string());
    app.ops.agents.agents =
        agents::items_from_metadata_response(sample_agents_metadata_response(vec![
            unkeyed, keyed, other,
        ]));

    app.ops.agents.query = "ALICE".to_string();
    assert!(app.filtered_agents().is_empty());
    app.execute_action(ActionId::CycleAgentFindScope, None);
    assert_eq!(app.ops.agents.query_scope, AgentQueryScope::Key);
    let filtered = app.filtered_agents();
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        filtered[0].identity().agent_id,
        "00000007-0000-8000-8000-000000000001"
    );
    let frame = render_app_text_at(&app, 180, 40);
    assert!(frame.contains("CartAgent(\"Alice\")"), "{frame}");
    assert!(
        frame.contains("00000007-0000-8000-8000-000000000001"),
        "{frame}"
    );

    app.ops.agents.query = "cartagent".to_string();
    assert_eq!(
        app.filtered_agents()
            .iter()
            .map(|agent| agent.agent_id.as_str())
            .collect::<Vec<_>>(),
        [
            "00000007-0000-8000-8000-000000000001",
            "00000007-0000-8000-8000-000000000003",
        ]
    );
    app.ops.agents.query = "000000000002".to_string();
    assert!(app.filtered_agents().is_empty());
    app.ops.agents.query_scope = AgentQueryScope::AgentId;
    let filtered = app.filtered_agents();
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        filtered[0].identity().agent_id,
        "00000007-0000-8000-8000-000000000002"
    );
    let details = build_ops_agent_details_lines(Some(filtered[0]), 0, &BTreeMap::new(), None, 40);
    let id_lines = details
        .iter()
        .skip_while(|line| !line.to_string().starts_with("AgentID"))
        .take_while(|line| !line.to_string().starts_with("Key"))
        .collect::<Vec<_>>();
    assert!(id_lines.iter().all(|line| line.width() <= 40));
    assert_eq!(
        id_lines
            .iter()
            .map(|line| line.to_string())
            .collect::<String>()
            .split_whitespace()
            .skip(1)
            .collect::<String>(),
        "00000007-0000-8000-8000-000000000002"
    );
    assert!(
        details.iter().any(|line| {
            line.to_string().split_whitespace().collect::<Vec<_>>() == ["Key", "-"]
        })
    );

    let mut agent = filtered[0].clone();
    agent.agent_key = Some(
        r#"ShoppingCart(user: "a-fairly-long-user-identifier", items: ["one", "two", "three"])"#
            .to_string(),
    );
    let details = build_ops_agent_details_lines(Some(&agent), 0, &BTreeMap::new(), None, 52);
    let key_lines = details
        .iter()
        .skip_while(|line| !line.to_string().starts_with("Key"))
        .take_while(|line| !line.to_string().starts_with("Status"))
        .map(|line| line.to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        key_lines,
        [
            "Key         ShoppingCart(",
            "              user: \"a-fairly-long-user-identifier\",",
            "              items: [\"one\", \"two\", \"three\"]",
            "            )",
        ]
    );
}

#[test]
fn agent_filter_is_literal_scoped_and_preserves_loaded_order() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();

    app.ops.agents.query = "ct1".to_string();
    assert!(app.filtered_agents().is_empty());

    app.ops.agents.query = "agent".to_string();
    assert!(app.filtered_agents().is_empty());
    app.ops.agents.query_scope = AgentQueryScope::AgentType;
    assert_eq!(
        app.filtered_agents()
            .iter()
            .map(|agent| agent.agent_id.as_str())
            .collect::<Vec<_>>(),
        vec!["cart-1", "cart-2", "order-1"]
    );

    app.ops.agents.query_scope = AgentQueryScope::Component;
    app.ops.agents.query = "cart".to_string();
    assert_eq!(
        app.filtered_agents()
            .iter()
            .map(|agent| agent.agent_id.as_str())
            .collect::<Vec<_>>(),
        vec!["cart-1", "cart-2"]
    );
}

#[test]
fn agent_find_scopes_loaded_rows_and_bulk_selection_preserves_hidden_agents() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    app.ops.agents.included = app
        .ops
        .agents
        .agents
        .iter()
        .map(AgentListItem::identity)
        .collect();
    app.ops.agents.query = "cart".to_string();
    app.ops.agents.query_scope = AgentQueryScope::Component;

    assert_eq!(app.filtered_agents().len(), 2);
    app.exclude_filtered_agents();

    assert_eq!(app.ops.agents.included.len(), 1);
    assert!(app.ops.agents.included.contains(&AgentIdentity {
        component: "orders".to_string(),
        agent_id: "order-1".to_string(),
    }));

    app.include_filtered_agents();
    assert_eq!(app.ops.agents.included.len(), 3);
}

#[test]
fn included_agent_scope_opens_a_sorted_retained_oplog_route() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    app.ops.agents.included = [
        AgentIdentity {
            component: "orders".to_string(),
            agent_id: "order-1".to_string(),
        },
        AgentIdentity {
            component: "cart".to_string(),
            agent_id: "cart-2".to_string(),
        },
    ]
    .into_iter()
    .collect();

    app.execute_action(ActionId::OpenAgentScopeInOplog, None);

    assert_eq!(app.ops.active_destination(), OpsDestination::Oplog);
    assert_eq!(
        app.ops.current_oplog(),
        Some(&OplogRoute {
            agents: vec![
                AgentIdentity {
                    component: "cart".to_string(),
                    agent_id: "cart-2".to_string(),
                },
                AgentIdentity {
                    component: "orders".to_string(),
                    agent_id: "order-1".to_string(),
                },
            ],
            focus: None,
            from_unix_nanos: None,
            to_unix_nanos: None,
        })
    );
}

#[test]
fn visible_agent_handoff_links_open_the_explicit_scope() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    app.ops.agents.included = [
        AgentIdentity {
            component: "orders".to_string(),
            agent_id: "order-1".to_string(),
        },
        AgentIdentity {
            component: "cart".to_string(),
            agent_id: "cart-2".to_string(),
        },
    ]
    .into_iter()
    .collect();

    let frame = render_app_text_at(&app, 140, 30);
    assert!(
        frame.contains("Related  ( Oplog )  ( Metrics )  ( Stream )"),
        "{frame}"
    );
    let oplog = snapshot_region(&app, RegionKind::OpsLink(OpsDestination::Oplog));
    assert!(
        app.geometry
            .region(RegionKind::OpsLink(OpsDestination::Metrics))
            .is_some()
    );
    assert!(
        app.geometry
            .region(RegionKind::OpsLink(OpsDestination::Stream))
            .is_none()
    );

    app.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), oplog.x, oplog.y),
        None,
    );

    assert_eq!(app.ops.active_destination(), OpsDestination::Oplog);
    assert_eq!(
        app.ops
            .current_oplog()
            .expect("visible Oplog link should retain scope")
            .agents
            .iter()
            .map(|agent| agent.agent_id.as_str())
            .collect::<Vec<_>>(),
        vec!["cart-2", "order-1"]
    );
}

#[test]
fn oplog_and_stream_headers_expose_exact_agent_transitions() {
    let mut app = test_app();
    let cart = AgentIdentity {
        component: "cart".to_string(),
        agent_id: "cart-1".to_string(),
    };
    let order = AgentIdentity {
        component: "orders".to_string(),
        agent_id: "order-1".to_string(),
    };
    app.ops.open_oplog(OplogRoute {
        agents: vec![cart.clone(), order.clone()],
        focus: None,
        from_unix_nanos: None,
        to_unix_nanos: None,
    });
    app.ops.oplog.representation = OplogRepresentation::Entries;
    app.ops.oplog.entries = vec![oplog::OplogEntry {
        component: order.component.clone(),
        agent_id: order.agent_id.clone(),
        presentation: crate::model::agent::oplog::OplogEntryPresentation {
            index: 7,
            timestamp: golem_common::model::Timestamp::from(7),
            kind: "Log".to_string(),
            group: None,
            detail: serde_json::json!({"message": "ready"}),
            attribution: None,
            entry: None,
            search_text: std::sync::OnceLock::new(),
        },
    }];

    let oplog_frame = render_app_text_at(&app, 140, 30);
    assert!(
        oplog_frame.contains("Related  ( Agent )  ( Metrics )  ( Stream )"),
        "{oplog_frame}"
    );
    let agent = snapshot_region(&app, RegionKind::OpsLink(OpsDestination::Agents));
    app.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), agent.x, agent.y),
        None,
    );
    assert_eq!(app.ops.current_agent(), Some(&order));

    app.ops.open_stream(cart.clone());
    let stream_frame = render_app_text_at(&app, 140, 30);
    assert!(
        stream_frame.contains("Related  ( Agent )  ( Oplog )  ( Metrics )"),
        "{stream_frame}"
    );
    let metrics = snapshot_region(&app, RegionKind::OpsLink(OpsDestination::Metrics));
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            metrics.x,
            metrics.y,
        ),
        None,
    );
    assert_eq!(app.ops.active_destination(), OpsDestination::Metrics);
    assert_eq!(app.ops.metrics.agent_scope, vec![cart]);
}

#[test]
fn passive_stream_handoff_never_retargets_a_live_session() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    app.ops.agents.selected = 1;
    let running = AgentIdentity {
        component: "cart".to_string(),
        agent_id: "cart-1".to_string(),
    };
    let selected = AgentIdentity {
        component: "cart".to_string(),
        agent_id: "cart-2".to_string(),
    };
    app.ops.stream.target = Some(running.clone());
    app.ops.stream.status = StreamStatus::Connected;

    let frame = render_app_text_at(&app, 140, 30);
    assert!(frame.contains("Stream"), "{frame}");
    assert!(
        app.geometry
            .region(RegionKind::OpsLink(OpsDestination::Stream))
            .is_none()
    );

    app.open_related_destination(OpsDestination::Stream, None);
    assert_eq!(app.ops.active_destination(), OpsDestination::Agents);
    assert_eq!(app.ops.stream.target, Some(running));

    app.ops.stream.disconnect();
    render_app_text_at(&app, 140, 30);
    let stream = snapshot_region(&app, RegionKind::OpsLink(OpsDestination::Stream));
    app.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), stream.x, stream.y),
        None,
    );
    assert_eq!(app.ops.current_stream(), Some(&selected));
    assert_eq!(app.ops.stream.target, None);
    assert_eq!(app.ops.stream.status, StreamStatus::Disconnected);
}

#[test]
fn agent_scope_is_retained_by_metrics_until_explicitly_cleared() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    app.ops.agents.included = [
        AgentIdentity {
            component: "orders".to_string(),
            agent_id: "order-1".to_string(),
        },
        AgentIdentity {
            component: "cart".to_string(),
            agent_id: "cart-1".to_string(),
        },
    ]
    .into_iter()
    .collect();

    app.execute_action(ActionId::OpenAgentScopeInMetrics, None);

    assert_eq!(app.ops.active_destination(), OpsDestination::Metrics);
    assert_eq!(
        app.ops
            .metrics
            .agent_scope
            .iter()
            .map(|agent| agent.agent_id.as_str())
            .collect::<Vec<_>>(),
        vec!["cart-1", "order-1"]
    );
    assert_eq!(
        app.metrics_query(MetricsLoad::Replace)
            .expect("metrics query")
            .agent_ids,
        vec!["cart-1", "order-1"]
    );
    assert!(
        palette_actions(PaletteScope::Context, &app)
            .iter()
            .any(|action| action.id == ActionId::UseEnvironmentMetricsScope)
    );
    let frame = render_app_text_at(&app, 160, 28);
    assert!(frame.contains("Scope 2 Agents"), "{frame}");

    app.execute_action(ActionId::UseEnvironmentMetricsScope, None);

    assert!(app.ops.metrics.agent_scope.is_empty());
    assert!(
        app.metrics_query(MetricsLoad::Replace)
            .expect("metrics query")
            .agent_ids
            .is_empty()
    );
    assert!(
        palette_actions(PaletteScope::Context, &app)
            .iter()
            .all(|action| action.id != ActionId::UseEnvironmentMetricsScope)
    );
}

#[test]
fn full_agent_route_handoffs_only_that_exact_agent() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    app.ops.agents.included = app
        .ops
        .agents
        .agents
        .iter()
        .map(AgentListItem::identity)
        .collect();
    let exact = AgentIdentity {
        component: "cart".to_string(),
        agent_id: "cart-2".to_string(),
    };
    app.ops.open_agent(exact.clone());

    let actions = palette_actions(PaletteScope::Context, &app);
    assert!(
        actions
            .iter()
            .any(|action| action.id == ActionId::OpenAgentScopeInOplog)
    );
    assert!(
        actions
            .iter()
            .any(|action| action.id == ActionId::OpenAgentScopeInMetrics)
    );

    app.execute_action(ActionId::OpenAgentScopeInMetrics, None);

    assert_eq!(app.ops.metrics.agent_scope, vec![exact]);
    assert_eq!(app.ops.metrics.scope_label(), "Agent cart-2");
}

#[test]
fn agent_handoff_actions_enforce_the_oplog_scope_limit() {
    let mut app = test_app();
    app.ops.agents.included = (0..=oplog::HARD_AGENT_LIMIT)
        .map(|index| AgentIdentity {
            component: "cart".to_string(),
            agent_id: format!("cart-{index}"),
        })
        .collect();

    assert_eq!(
        app.action_availability(action(ActionId::OpenAgentScopeInOplog)),
        ActionAvailability::Unavailable("include at most 20 Agents")
    );
    assert_eq!(
        app.action_availability(action(ActionId::OpenAgentScopeInMetrics)),
        ActionAvailability::Unavailable("include at most 20 Agents")
    );
}

#[test]
fn stream_uses_one_included_agent_and_rejects_a_mixed_set() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    let included = AgentIdentity {
        component: "orders".to_string(),
        agent_id: "order-1".to_string(),
    };
    app.ops.agents.included.insert(included.clone());

    assert_eq!(app.stream_target_candidate(), Some(included));

    app.ops.agents.included.insert(AgentIdentity {
        component: "cart".to_string(),
        agent_id: "cart-1".to_string(),
    });
    assert!(app.stream_target_candidate().is_none());
    assert_eq!(
        app.action_availability(action(ActionId::ToggleAgentStream)),
        ActionAvailability::Unavailable("select one exact Agent")
    );
}

#[test]
fn plain_oplog_navigation_does_not_adopt_hidden_agent_selection() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    app.ops.select_destination(OpsDestination::Oplog);

    app.refresh_oplog(None);

    assert!(app.oplog_scope().is_none());
    assert!(
        app.ops
            .oplog
            .error
            .as_deref()
            .is_some_and(|error| error.contains("has no Agent scope"))
    );
}

#[test]
fn agent_dataset_picker_uses_loaded_component_and_type_choices() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();

    app.handle_key(modified_key(KeyCode::Char('f'), KeyModifiers::CONTROL));
    let frame = render_app_text_at(&app, 100, 30);

    assert_eq!(app.mode, InteractionMode::AgentDatasetFilter);
    assert!(frame.contains("Agent dataset"), "{frame}");
    assert!(
        frame.contains("Server-side filter · 5/5 choices"),
        "{frame}"
    );
    assert!(frame.contains("cart"), "{frame}");
    assert!(frame.contains("CartAgent"), "{frame}");
    assert!(frame.contains('│'), "{frame}");
    assert!(!frame.contains("cartCartAgent"), "{frame}");
    assert!(frame.contains("↑/↓ Navigate"), "{frame}");
}

#[test]
fn agent_dataset_picker_literal_searches_components_and_agent_types() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    app.handle_key(modified_key(KeyCode::Char('f'), KeyModifiers::CONTROL));

    for character in "oRdErAgEnT".chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }
    let filter = app
        .ops
        .agents
        .dataset_filter
        .as_ref()
        .expect("dataset filter");
    assert_eq!(filter.filtered_indices().len(), 1);
    assert!(matches!(
        filter.selected_choice(),
        Some(AgentDatasetScope::AgentType { agent_type, .. }) if agent_type == "OrderAgent"
    ));
    let frame = render_app_text_at(&app, 100, 30);
    assert!(frame.contains("1/5 choices"), "{frame}");
    assert!(frame.contains("OrderAgent"), "{frame}");

    app.handle_key(modified_key(KeyCode::Char('u'), KeyModifiers::CONTROL));
    for character in "odrar".chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }
    assert!(
        app.ops
            .agents
            .dataset_filter
            .as_ref()
            .expect("dataset filter")
            .filtered_indices()
            .is_empty()
    );
    let frame = render_app_text_at(&app, 100, 30);
    assert!(
        frame.contains("No component or agent type matches"),
        "{frame}"
    );

    app.handle_key(modified_key(KeyCode::Char('u'), KeyModifiers::CONTROL));
    for character in "OrderAgent".chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        app.ops.agents.dataset_scope,
        AgentDatasetScope::AgentType {
            component: "orders".to_string(),
            agent_type: "OrderAgent".to_string(),
        }
    );
}

#[test]
fn agent_columns_offer_live_operational_fields_and_navigation_hint() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();

    app.execute_action(ActionId::OpenAgentColumns, None);
    let frame = render_app_text_at(&app, 100, 30);

    assert_eq!(app.mode, InteractionMode::AgentColumns);
    assert!(frame.contains("Revision"), "{frame}");
    assert!(frame.contains("Pending"), "{frame}");
    assert!(frame.contains("Created at"), "{frame}");
    assert!(frame.contains("↑/↓ Navigate"), "{frame}");
}

#[test]
fn agent_table_panning_uses_the_rendered_list_width() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();

    render_app_text_at(&app, 50, 24);
    let narrow_width = app.ops.agents.table_viewport_width.get();
    assert!(narrow_width > 0);
    assert_ne!(narrow_width, 72);
    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.ops.agents.table.horizontal_offset, 1);

    render_app_text_at(&app, 200, 24);
    assert!(app.ops.agents.table_viewport_width.get() > narrow_width);
    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.ops.agents.table.horizontal_offset, 0);
}

#[test]
fn resetting_agent_dataset_invalidates_an_in_flight_refresh() {
    let mut app = test_app();
    let (tx, _rx) = test_event_channel();
    app.ops.agents.refresh_generation = 4;
    app.ops.agents.refresh_context_id = Some(TuiContextId::new(1));
    app.ops.agents.refresh_running = true;

    app.reset_agent_dataset();
    assert_eq!(app.ops.agents.refresh_generation, 5);
    assert!(!app.ops.agents.refresh_running);

    app.handle_event(
        TuiEvent::Ops(OpsEvent::AgentRefreshFinished {
            generation: 4,
            append: false,
            result: agent_refresh_success(
                1,
                sample_agents_metadata_response(vec![sample_agent_metadata_view(
                    "old-dataset",
                    "OldAgent(\"stale\")",
                    AgentStatus::Running,
                )]),
            ),
        }),
        &tx,
    );

    assert!(app.ops.agents.agents.is_empty());
}

#[test]
fn details_focus_scroll_and_split_resize_are_keyboard_accessible() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    app.ops.agents.agents[0].raw = serde_json::json!({
        "values": (0..100).collect::<Vec<_>>()
    });
    render_app_text_at(&app, 120, 30);

    app.handle_key(key(KeyCode::Tab));
    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(app.ops.agents.focus, AgentOverviewFocus::Details);
    assert!(app.ops.agents.details_scroll > 0);

    let old_ratio = app
        .layout
        .ops_panes(layout::OpsLayoutId::Agents)
        .primary_ratio;
    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('l')));
    app.handle_key(key(KeyCode::Right));
    assert!(
        app.layout
            .ops_panes(layout::OpsLayoutId::Agents)
            .primary_ratio
            > old_ratio
    );
}

#[test]
fn details_focus_and_resize_shortcuts_are_visible_and_work_from_find() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    render_app_text_at(&app, 120, 30);

    app.handle_key(key(KeyCode::Char('c')));
    assert_eq!(app.mode, InteractionMode::AgentFilter);

    let old_ratio = app
        .layout
        .ops_panes(layout::OpsLayoutId::Agents)
        .primary_ratio;
    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('l')));
    app.handle_key(key(KeyCode::Right));
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.mode, InteractionMode::AgentFilter);
    assert!(
        app.layout
            .ops_panes(layout::OpsLayoutId::Agents)
            .primary_ratio
            > old_ratio
    );

    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.mode, InteractionMode::Normal);
    assert_eq!(app.ops.agents.focus, AgentOverviewFocus::Details);
    assert!(app.ops.agents.detail_visible);

    let frame = render_app_text_at(&app, 120, 30);
    assert!(frame.contains("tab / shift+tab Focus pane"), "{frame}");
    assert!(frame.contains("ctrl+x l Layout"), "{frame}");

    app.handle_key(key(KeyCode::BackTab));
    assert_eq!(app.ops.agents.focus, AgentOverviewFocus::List);
}

#[test]
fn control_arrows_are_not_consumed_for_pane_focus() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    render_app_text_at(&app, 120, 30);

    app.handle_key(modified_key(KeyCode::Right, KeyModifiers::CONTROL));

    assert_eq!(app.ops.agents.focus, AgentOverviewFocus::List);
    assert_eq!(app.mode, InteractionMode::Normal);
}

#[test]
fn leader_shortcuts_remain_available_while_find_is_editing() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    app.handle_key(key(KeyCode::Char('c')));
    assert_eq!(app.mode, InteractionMode::AgentFilter);

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('a')));

    assert_eq!(app.mode, InteractionMode::Palette);
    assert_eq!(app.palette.scope, PaletteScope::Context);
    assert_eq!(app.ops.agents.query, "c");
}

#[test]
fn modified_agent_shortcuts_remain_available_while_find_is_editing() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();

    app.handle_key(key(KeyCode::Char('c')));
    assert_eq!(app.mode, InteractionMode::AgentFilter);
    assert_eq!(app.ops.agents.query, "c");

    let selected = app.filtered_agents()[app.ops.agents.selected].identity();
    app.handle_key(modified_key(KeyCode::Char(' '), KeyModifiers::CONTROL));
    assert!(app.ops.agents.included.contains(&selected));
    assert_eq!(app.mode, InteractionMode::AgentFilter);

    app.handle_key(modified_key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert_eq!(app.mode, InteractionMode::Palette);
}

#[test]
fn agent_details_show_agent_metadata_before_agent_type_metadata() {
    let agents = sample_agents();
    let mut agent_types = BTreeMap::new();
    agent_types.insert(
        ("cart".to_string(), "CartAgent".to_string()),
        serde_json::json!({"type": "CartAgent"}),
    );

    let text = build_ops_agent_details_lines(agents.first(), 0, &agent_types, None, 80)
        .iter()
        .map(|line| {
            line.spans.iter().fold(String::new(), |mut text, span| {
                text.push_str(&span.content);
                text
            })
        })
        .collect::<Vec<_>>()
        .join("\n");

    let agent_metadata = text.find("Agent metadata").expect("agent metadata heading");
    let agent_type_metadata = text
        .find("Agent type metadata")
        .expect("agent type metadata heading");
    assert!(agent_metadata < agent_type_metadata, "{text}");
}

#[test]
fn agent_id_list_and_detail_spans_share_semantic_highlighting() {
    let id = r#"Cart("ann", 42, true)"#;
    let cell = agent_id_table_cell(id);
    let detail = agent_id_line_spans(id);

    assert_eq!(
        cell.spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        id
    );
    assert!(
        cell.spans
            .iter()
            .any(|span| { span.text == r#""ann""# && span.tone == Some(CellTone::Success) })
    );
    assert!(
        cell.spans
            .iter()
            .any(|span| span.text == "42" && span.tone == Some(CellTone::Info))
    );
    assert!(
        cell.spans
            .iter()
            .any(|span| span.text == "true" && span.tone == Some(CellTone::Warning))
    );
    assert_eq!(
        detail.iter().fold(String::new(), |mut text, span| {
            text.push_str(&span.content);
            text
        }),
        id
    );
    assert!(
        detail
            .iter()
            .any(|span| span.style.fg == Some(theme().success))
    );
    assert!(
        detail
            .iter()
            .any(|span| span.style.fg == Some(theme().info))
    );
    assert!(
        detail
            .iter()
            .any(|span| span.style.fg == Some(theme().marker))
    );
}

#[test]
fn agent_find_exposes_only_explicit_scopes() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    app.mode.replace(InteractionMode::AgentFilter);

    for (scope, label) in [
        (AgentQueryScope::AgentId, "AgentID"),
        (AgentQueryScope::Key, "Key"),
        (AgentQueryScope::Component, "Component"),
        (AgentQueryScope::AgentType, "Agent type"),
    ] {
        app.ops.agents.query_scope = scope;
        let frame = render_app_text_at(&app, 120, 30);
        assert!(frame.contains(label), "missing scope {label}:\n{frame}");
        assert!(!frame.contains("All fields"), "{frame}");
    }
}

#[test]
fn production_shell_exposes_dev_and_ops_workspaces() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();

    let frame = render_app_text_at(&app, 120, 30);

    assert!(frame.contains("[ Ops ]"), "{frame}");
    assert!(frame.contains("Agents / Overview"), "{frame}");
    assert!(frame.contains("sample-app/local/local"), "{frame}");
    assert!(frame.contains("( Dev )"), "{frame}");
    assert!(!frame.contains("Home"), "{frame}");
}

#[test]
fn production_metrics_view_waits_for_real_local_samples() {
    let mut app = test_app();

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('v')));
    app.handle_key(key(KeyCode::Char('m')));
    let frame = render_app_text_at(&app, 120, 28);

    assert_eq!(app.ops.active_destination(), OpsDestination::Metrics);
    assert!(frame.contains("[ Metrics ]"), "{frame}");
    assert!(frame.contains("View  [Dashboard] Explore"), "{frame}");
    assert!(
        frame.contains("No dashboard snapshot is available"),
        "{frame}"
    );
    assert!(!frame.contains("golem.agent.invocations"), "{frame}");
}

#[test]
fn overview_cockpit_is_lightweight_responsive_and_routes_explicitly() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Overview);
    app.ops.metrics.agent_scope = vec![AgentIdentity {
        component: "cart".to_string(),
        agent_id: "cart-1".to_string(),
    }];
    let mut environment = sample_ops_environment_snapshot("12");
    environment.deployment = Some(OpsDeploymentSnapshot {
        deployment_revision: "12".to_string(),
        version: "demo-12".to_string(),
        hash: "d933d8d24db984b94aa1".to_string(),
    });
    app.ops.environment.snapshot = Some(environment);
    let capability = sample_overview_capability(1_000_000_000_000);
    app.ops.overview.observability.value = Some(OverviewObservability {
        capability: Some(capability),
    });

    let frame = render_app_text_at(&app, 120, 30);
    assert!(frame.contains("Environment  current state"), "{frame}");
    assert!(frame.contains("revision 12 · demo-12"), "{frame}");
    assert!(
        frame.contains("Find Agents and choose investigation scope"),
        "{frame}"
    );
    assert!(
        frame.contains("Open curated dashboards or metric Explore"),
        "{frame}"
    );
    assert!(!frame.contains("Invocations started"), "{frame}");
    for (width, height) in [(100, 18), (60, 18), (24, 8), (1, 1)] {
        render_app_text_at(&app, width, height);
    }

    app.ops.overview.selected_item = 3;
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.ops.active_destination(), OpsDestination::Metrics);
    assert_eq!(app.ops.metrics.source, LocalMetricSource::Agents);
    assert_eq!(app.ops.metrics.mode, MetricsMode::Dashboard);
    assert_eq!(app.ops.metrics.range, metrics::MetricsRange::Minutes15);
    assert!(app.ops.metrics.agent_scope.is_empty());
}

#[test]
fn overview_issues_link_to_the_owning_destination() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Overview);
    app.ops.overview.observability.value = Some(OverviewObservability { capability: None });
    app.ops.overview.selected_item = 6;
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.ops.current_route(), &OpsRoute::OverviewIssues);
    let frame = render_app_text_at(&app, 80, 20);
    assert!(
        frame.contains("Local observability is unavailable"),
        "{frame}"
    );

    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.ops.active_destination(), OpsDestination::Metrics);
}

#[test]
fn production_metrics_dashboard_renders_typed_stats_and_series() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Metrics);
    app.ops.metrics.dashboard = Some(LocalMetricDashboardResponse {
        source: LocalMetricSource::Agents,
        range: LocalMetricTimeRange {
            from_unix_nanos: 10,
            to_unix_nanos: 40,
        },
        generated_at_unix_nanos: 40,
        freshest_sample_unix_nanos: Some(30),
        stats: vec![LocalMetricDashboardStat {
            id: "invocations".to_string(),
            label: "Invocations started".to_string(),
            value: Some(42.0),
            unit: "1".to_string(),
            approximate: false,
        }],
        panels: vec![LocalMetricDashboardPanel {
            id: "invocation-rate".to_string(),
            title: "Invocation rate".to_string(),
            kind: LocalMetricDashboardPanelKind::TimeSeries,
            series: vec![LocalMetricDashboardSeries {
                key: "all".to_string(),
                label: "All invocations".to_string(),
                unit: "invocations/s".to_string(),
                samples: vec![
                    LocalMetricSample {
                        timestamp_unix_nanos: 10,
                        value: 1.0,
                        statistic: "rate".to_string(),
                        source_oplog_index: None,
                    },
                    LocalMetricSample {
                        timestamp_unix_nanos: 20,
                        value: 2.0,
                        statistic: "rate".to_string(),
                        source_oplog_index: None,
                    },
                ],
                latest_value: Some(2.0),
                approximate: false,
            }],
            empty_reason: None,
            observed_from_unix_nanos: Some(10),
            observed_to_unix_nanos: Some(20),
            approximate: false,
        }],
    });

    let frame = render_app_text_at(&app, 120, 28);

    assert!(frame.contains("Invocations started"), "{frame}");
    assert!(frame.contains("42"), "{frame}");
    assert!(frame.contains("Invocation rate"), "{frame}");
    assert!(frame.contains("All invocations"), "{frame}");
}

#[test]
fn metrics_dashboard_windows_panels_without_squeezing_and_supports_pointer_scrolling() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Metrics);
    app.ops.metrics.dashboard = Some(sample_metrics_dashboard(6));

    render_app_text_at(&app, 60, 24);

    let visible = app.ops.metrics.dashboard_visible_count.get();
    assert!((1..6).contains(&visible));
    assert_eq!(app.ops.metrics.dashboard_first_visible.get(), 0);
    assert_eq!(app.ops.metrics.dashboard_columns.get(), 1);
    let first_panel = snapshot_region(&app, RegionKind::MetricsPanel(0));
    assert!(first_panel.height >= 6, "{first_panel:?}");
    let scrollbar = snapshot_region(
        &app,
        RegionKind::Scrollbar(ScrollbarTarget::MetricsDashboard),
    );
    assert_eq!(first_panel.right(), scrollbar.x);

    app.handle_mouse(
        mouse(
            MouseEventKind::ScrollDown,
            first_panel.x.saturating_add(1),
            first_panel.y.saturating_add(1),
        ),
        None,
    );
    assert_eq!(app.ops.metrics.selected_panel, 3);

    render_app_text_at(&app, 60, 24);
    let first_visible = app.ops.metrics.dashboard_first_visible.get();
    assert!(first_visible > 0);
    assert!(
        (first_visible..first_visible + app.ops.metrics.dashboard_visible_count.get()).contains(&3)
    );
    snapshot_region(&app, RegionKind::MetricsPanel(3));

    let scrollbar = snapshot_region(
        &app,
        RegionKind::Scrollbar(ScrollbarTarget::MetricsDashboard),
    );
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            scrollbar.x,
            scrollbar.bottom().saturating_sub(1),
        ),
        None,
    );
    assert_eq!(app.ops.metrics.selected_panel, 5);

    render_app_text_at(&app, 60, 24);
    snapshot_region(&app, RegionKind::MetricsPanel(5));

    app.ops.metrics.selected_panel = 1;
    app.ops.metrics.dashboard_first_visible.set(0);
    render_app_text_at(&app, 140, 20);
    assert_eq!(app.ops.metrics.dashboard_columns.get(), 2);
    let left_panel = snapshot_region(&app, RegionKind::MetricsPanel(0));
    let right_panel = snapshot_region(&app, RegionKind::MetricsPanel(1));
    assert_eq!(left_panel.y, right_panel.y);
    assert!(left_panel.height >= 6, "{left_panel:?}");
    let scrollbar = snapshot_region(
        &app,
        RegionKind::Scrollbar(ScrollbarTarget::MetricsDashboard),
    );
    assert_eq!(right_panel.right(), scrollbar.x);
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            scrollbar.x,
            scrollbar.bottom().saturating_sub(1),
        ),
        None,
    );
    assert_eq!(app.ops.metrics.selected_panel, 5);
}

#[test]
fn metrics_dashboard_panel_expands_and_inspects_exact_samples() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Metrics);
    app.ops.metrics.dashboard = Some(LocalMetricDashboardResponse {
        source: LocalMetricSource::Agents,
        range: LocalMetricTimeRange {
            from_unix_nanos: 10,
            to_unix_nanos: 20,
        },
        generated_at_unix_nanos: 20,
        freshest_sample_unix_nanos: Some(20),
        stats: Vec::new(),
        panels: vec![LocalMetricDashboardPanel {
            id: "invocation-rate".to_string(),
            title: "Invocation rate".to_string(),
            kind: LocalMetricDashboardPanelKind::TimeSeries,
            series: vec![LocalMetricDashboardSeries {
                key: "all".to_string(),
                label: "All invocations".to_string(),
                unit: "invocations/s".to_string(),
                samples: vec![
                    LocalMetricSample {
                        timestamp_unix_nanos: 10,
                        value: 1.0,
                        statistic: "rate".to_string(),
                        source_oplog_index: Some(7),
                    },
                    LocalMetricSample {
                        timestamp_unix_nanos: 20,
                        value: 2.0,
                        statistic: "rate".to_string(),
                        source_oplog_index: Some(8),
                    },
                ],
                latest_value: Some(2.0),
                approximate: false,
            }],
            empty_reason: None,
            observed_from_unix_nanos: Some(10),
            observed_to_unix_nanos: Some(20),
            approximate: false,
        }],
    });

    render_app_text_at(&app, 120, 28);
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        app.ops.current_route(),
        &OpsRoute::MetricsPanel("invocation-rate".to_string())
    );
    let frame = render_app_text_at(&app, 120, 28);
    assert!(frame.contains("Metrics / Invocation rate"), "{frame}");
    assert!(frame.contains("oplog #8"), "{frame}");

    app.handle_key(modified_key(KeyCode::Left, KeyModifiers::SHIFT));
    let frame = render_app_text_at(&app, 120, 28);
    assert!(frame.contains("oplog #7"), "{frame}");

    let chart = snapshot_region(&app, RegionKind::MetricsChart);
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            chart.x + chart.width.saturating_sub(1),
            chart.y,
        ),
        None,
    );
    assert_eq!(app.ops.metrics.chart_cursor, Some(1));

    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.ops.current_route(), &OpsRoute::Root);
    render_app_text_at(&app, 120, 28);
    let panel = snapshot_region(&app, RegionKind::MetricsPanel(0));
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            panel.x + 1,
            panel.y + 1,
        ),
        None,
    );
    assert!(matches!(
        app.ops.current_route(),
        OpsRoute::MetricsPanel(panel_id) if panel_id == "invocation-rate"
    ));
}

#[test]
fn metrics_live_mode_is_visible_and_modifier_toggleable() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Metrics);

    app.handle_key(modified_key(KeyCode::Char('l'), KeyModifiers::CONTROL));

    assert!(!app.ops.metrics.live);
    let frame = render_app_text_at(&app, 120, 28);
    assert!(frame.contains("[Paused]"), "{frame}");

    app.handle_key(modified_key(KeyCode::Char('l'), KeyModifiers::CONTROL));

    assert!(app.ops.metrics.live);
    let frame = render_app_text_at(&app, 120, 28);
    assert!(frame.contains("[Live]"), "{frame}");
}

#[test]
fn metrics_range_form_applies_absolute_range_and_pauses_live() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Metrics);
    app.ops.metrics.live = true;

    app.handle_key(modified_key(KeyCode::Char('t'), KeyModifiers::CONTROL));

    assert_eq!(app.mode, InteractionMode::MetricsRange);
    let frame = render_app_text_at(&app, 100, 28);
    assert!(frame.contains("Metrics time range"), "{frame}");
    assert!(frame.contains("Preset"), "{frame}");
    assert!(frame.contains("From UTC"), "{frame}");
    assert!(frame.contains("To UTC"), "{frame}");
    assert!(frame.contains("Apply / edit"), "{frame}");
    render_app_text_at(&app, 1, 1);

    let form = app.metrics_range_form.as_mut().unwrap();
    form.custom = true;
    form.from = TextEditState::new("2026-10-09T10:00:00.000Z");
    form.to = TextEditState::new("2026-10-09T11:30:00.000Z");
    app.handle_key(key(KeyCode::Enter));

    let expected =
        parse_metrics_range("2026-10-09T10:00:00.000Z", "2026-10-09T11:30:00.000Z").unwrap();
    assert_eq!(app.ops.metrics.range, MetricsRange::Custom(expected));
    assert!(!app.ops.metrics.live);
    assert_eq!(app.mode, InteractionMode::Normal);
    assert!(app.metrics_range_form.is_none());

    app.handle_key(modified_key(KeyCode::Char('l'), KeyModifiers::CONTROL));
    assert_eq!(app.mode, InteractionMode::MetricsRange);
    assert!(
        app.metrics_range_form
            .as_ref()
            .and_then(|form| form.error.as_deref())
            .is_some_and(|error| error.contains("requires a relative preset"))
    );
}

#[test]
fn metrics_range_form_keeps_invalid_absolute_input_open() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Metrics);
    app.handle_key(modified_key(KeyCode::Char('t'), KeyModifiers::CONTROL));
    let form = app.metrics_range_form.as_mut().unwrap();
    form.custom = true;
    form.from = TextEditState::new("2026-10-09T12:00:00Z");
    form.to = TextEditState::new("2026-10-09T11:00:00Z");

    app.handle_key(key(KeyCode::Enter));

    assert_eq!(app.mode, InteractionMode::MetricsRange);
    assert!(
        app.metrics_range_form
            .as_ref()
            .and_then(|form| form.error.as_deref())
            .is_some_and(|error| error.contains("earlier than To"))
    );
    let frame = render_app_text_at(&app, 100, 28);
    assert!(frame.contains("From must be earlier than To"), "{frame}");
}

#[test]
fn metrics_range_editor_shows_cursor_and_editing_help() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Metrics);
    app.handle_key(modified_key(KeyCode::Char('t'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));

    assert!(app.metrics_range_form.as_ref().unwrap().editing);
    let (_, cursor) = render_app_text_and_cursor(&app);
    let buffer = render_app_buffer_at(&app, 100, 24);
    assert_ne!((cursor.x, cursor.y), (0, 0));
    assert_eq!(buffer[(cursor.x, cursor.y)].bg, theme().input_background);
    let frame = render_buffer_text(&buffer);
    assert!(frame.contains("enter Done"), "{frame}");
    assert!(frame.contains("esc Cancel edit"), "{frame}");
}

#[test]
fn metrics_range_form_applies_presets_and_custom_range_is_exact() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Metrics);
    app.handle_key(modified_key(KeyCode::Char('t'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Right));
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.ops.metrics.range, MetricsRange::Hour1);

    let range = LocalMetricTimeRange {
        from_unix_nanos: 123,
        to_unix_nanos: 456,
    };
    assert_eq!(metrics::current_range(MetricsRange::Custom(range)), range);
}

#[test]
fn metrics_explore_marks_and_limits_compatible_series_overlays() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Metrics);
    app.ops.metrics.mode = MetricsMode::Explore;
    app.ops.metrics.focus = MetricsFocus::Series;
    app.ops.metrics.families = vec![LocalMetricFamily {
        name: "golem.agent.counter".to_string(),
        description: "Counter events".to_string(),
        unit: "1".to_string(),
        kind: LocalMetricKind::Counter,
        temporality: LocalMetricTemporality::Delta,
        category: "agent".to_string(),
        series_count: 2,
        latest_value: Some(2.0),
        latest_unix_nanos: Some(20),
    }];
    let series = |key: &str, statistic: &str| LocalMetricSeries {
        series_key: key.to_string(),
        statistic: statistic.to_string(),
        temporality: LocalMetricTemporality::Delta,
        attributes: BTreeMap::new(),
        environment_id: None,
        component_id: None,
        agent_id: Some(key.to_string()),
        agent_type: Some("Counter".to_string()),
        latest_value: Some(2.0),
        latest_unix_nanos: Some(20),
    };
    app.ops.metrics.series = vec![series("agent-a", "value"), series("agent-b", "value")];
    app.ops.metrics.selected_series = 1;
    app.ops.metrics.selected_series_keys = vec!["agent-a".to_string()];
    app.ops.metrics.series_samples = vec![metrics::MetricsSeriesSamples {
        series_key: "agent-a".to_string(),
        response: LocalMetricSamplesResponse {
            samples: vec![LocalMetricSample {
                timestamp_unix_nanos: 10,
                value: 1.0,
                statistic: "value".to_string(),
                source_oplog_index: Some(7),
            }],
            observed_from_unix_nanos: Some(10),
            observed_to_unix_nanos: Some(10),
            original_point_count: 1,
            approximate: false,
            bucket_width_unix_nanos: None,
        },
    }];

    app.handle_key(modified_key(KeyCode::Char(' '), KeyModifiers::CONTROL));

    assert_eq!(
        app.ops.metrics.selected_series_keys,
        vec!["agent-a".to_string(), "agent-b".to_string()]
    );
    let frame = render_app_text_at(&app, 120, 28);
    assert!(frame.contains("2/6 shown"), "{frame}");
    assert_eq!(frame.matches("[x]").count(), 2, "{frame}");

    app.ops.metrics.series.push(series("sum-series", "sum"));
    app.ops.metrics.selected_series = 2;
    app.handle_key(modified_key(KeyCode::Char(' '), KeyModifiers::CONTROL));

    assert_eq!(app.ops.metrics.selected_series_keys.len(), 2);
    assert!(
        app.ops
            .metrics
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("same statistic and temporality"))
    );
}

#[test]
fn exact_explore_sample_opens_a_retained_oplog_route() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    app.ops.select_destination(OpsDestination::Metrics);
    app.ops.metrics.mode = MetricsMode::Explore;
    app.ops.metrics.focus = MetricsFocus::Chart;
    app.ops.metrics.series = vec![LocalMetricSeries {
        series_key: "cart-invocations".to_string(),
        statistic: "value".to_string(),
        temporality: LocalMetricTemporality::Delta,
        attributes: BTreeMap::new(),
        environment_id: None,
        component_id: None,
        agent_id: Some("cart-1".to_string()),
        agent_type: Some("CartAgent".to_string()),
        latest_value: Some(1.0),
        latest_unix_nanos: Some(20),
    }];
    app.ops.metrics.series_samples = vec![metrics::MetricsSeriesSamples {
        series_key: "cart-invocations".to_string(),
        response: LocalMetricSamplesResponse {
            samples: vec![LocalMetricSample {
                timestamp_unix_nanos: 20,
                value: 1.0,
                statistic: "value".to_string(),
                source_oplog_index: Some(73),
            }],
            observed_from_unix_nanos: Some(20),
            observed_to_unix_nanos: Some(20),
            original_point_count: 1,
            approximate: false,
            bucket_width_unix_nanos: None,
        },
    }];

    let frame = render_app_text_at(&app, 140, 32);
    assert!(
        frame.contains("Related  ( Agent )  ( Oplog )  ( Stream )"),
        "{frame}"
    );
    assert!(
        app.geometry
            .region(RegionKind::OpsLink(OpsDestination::Agents))
            .is_some()
    );
    assert!(
        app.geometry
            .region(RegionKind::OpsLink(OpsDestination::Stream))
            .is_some()
    );
    let oplog = snapshot_region(&app, RegionKind::OpsLink(OpsDestination::Oplog));
    app.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), oplog.x, oplog.y),
        None,
    );

    assert_eq!(app.ops.active_destination(), OpsDestination::Oplog);
    assert_eq!(
        app.ops.current_route(),
        &OpsRoute::Oplog(OplogRoute {
            agents: vec![AgentIdentity {
                component: "cart".to_string(),
                agent_id: "cart-1".to_string(),
            }],
            focus: Some(OplogEntryIdentity {
                agent: AgentIdentity {
                    component: "cart".to_string(),
                    agent_id: "cart-1".to_string(),
                },
                index: 73,
            }),
            from_unix_nanos: None,
            to_unix_nanos: None,
        })
    );
    assert_eq!(app.ops.oplog.representation, OplogRepresentation::Entries);
    assert_eq!(
        app.ops.oplog.pending_focus,
        Some((
            OplogAgent {
                component: "cart".to_string(),
                agent_id: "cart-1".to_string(),
            },
            73,
        ))
    );
}

#[test]
fn aggregate_explore_sample_opens_its_scoped_oplog_bucket() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    app.ops.select_destination(OpsDestination::Metrics);
    app.ops.metrics.mode = MetricsMode::Explore;
    app.ops.metrics.focus = MetricsFocus::Chart;
    app.ops.metrics.time_range = Some(LocalMetricTimeRange {
        from_unix_nanos: 0,
        to_unix_nanos: 100,
    });
    app.ops.metrics.series = vec![LocalMetricSeries {
        series_key: "cart-invocations".to_string(),
        statistic: "value".to_string(),
        temporality: LocalMetricTemporality::Delta,
        attributes: BTreeMap::new(),
        environment_id: None,
        component_id: None,
        agent_id: Some("cart-1".to_string()),
        agent_type: Some("CartAgent".to_string()),
        latest_value: Some(4.0),
        latest_unix_nanos: Some(40),
    }];
    app.ops.metrics.series_samples = vec![metrics::MetricsSeriesSamples {
        series_key: "cart-invocations".to_string(),
        response: LocalMetricSamplesResponse {
            samples: vec![LocalMetricSample {
                timestamp_unix_nanos: 40,
                value: 4.0,
                statistic: "value".to_string(),
                source_oplog_index: None,
            }],
            observed_from_unix_nanos: Some(30),
            observed_to_unix_nanos: Some(45),
            original_point_count: 12,
            approximate: true,
            bucket_width_unix_nanos: Some(25),
        },
    }];

    app.handle_key(key(KeyCode::Enter));

    assert_eq!(app.ops.active_destination(), OpsDestination::Oplog);
    assert_eq!(
        app.ops.current_route(),
        &OpsRoute::Oplog(OplogRoute {
            agents: vec![AgentIdentity {
                component: "cart".to_string(),
                agent_id: "cart-1".to_string(),
            }],
            focus: None,
            from_unix_nanos: Some(25),
            to_unix_nanos: Some(50),
        })
    );
    assert_eq!(app.ops.oplog.representation, OplogRepresentation::Grouped);
    assert_eq!(
        app.ops.oplog.applied_query.from,
        datetime_from_unix_nanos(25)
    );
    assert_eq!(app.ops.oplog.applied_query.to, datetime_from_unix_nanos(50));
}

#[test]
fn aggregate_metric_bucket_is_clamped_to_the_loaded_range() {
    assert_eq!(
        metric_bucket_range(
            LocalMetricTimeRange {
                from_unix_nanos: 10,
                to_unix_nanos: 50,
            },
            16,
            49,
        ),
        Some(LocalMetricTimeRange {
            from_unix_nanos: 42,
            to_unix_nanos: 50,
        })
    );
    assert_eq!(
        metric_bucket_range(
            LocalMetricTimeRange {
                from_unix_nanos: 10,
                to_unix_nanos: 50,
            },
            0,
            20,
        ),
        None
    );
}

#[test]
fn metrics_append_pages_preserve_selection_and_deduplicate_rows() {
    let family = |name: &str| LocalMetricFamily {
        name: name.to_string(),
        description: String::new(),
        unit: "1".to_string(),
        kind: LocalMetricKind::Counter,
        temporality: LocalMetricTemporality::Delta,
        category: "agent".to_string(),
        series_count: 1,
        latest_value: Some(1.0),
        latest_unix_nanos: Some(10),
    };
    let series = |key: &str| LocalMetricSeries {
        series_key: key.to_string(),
        statistic: "value".to_string(),
        temporality: LocalMetricTemporality::Delta,
        attributes: BTreeMap::new(),
        environment_id: None,
        component_id: None,
        agent_id: Some(key.to_string()),
        agent_type: None,
        latest_value: Some(1.0),
        latest_unix_nanos: Some(10),
    };
    let capability = || LocalObservabilityCapability {
        status: LocalObservabilityStatus::Ready,
        message: None,
        exporter_name: "test".to_string(),
        exporter_version: "1".to_string(),
        sample_interval_seconds: 5,
        retention_days: 7,
        retention_bytes: 1024,
        discarded_points: 0,
        last_service_sample_unix_nanos: Some(10),
        last_agent_ingest_unix_nanos: Some(10),
    };
    let mut app = test_app();
    app.ops.metrics.generation = 3;
    app.ops.metrics.context_id = Some(TuiContextId::new(9));
    app.ops.metrics.loading = true;
    app.ops.metrics.families = vec![family("a")];
    app.ops.metrics.series = vec![series("one")];

    app.finish_metrics_refresh(
        3,
        TuiContextTaskResult::new(
            TuiContextId::new(9),
            Ok(MetricsRefreshPayload {
                capability: capability(),
                source: LocalMetricSource::Agents,
                mode: MetricsMode::Explore,
                load: MetricsLoad::AppendFamilies,
                time_range: LocalMetricTimeRange {
                    from_unix_nanos: 0,
                    to_unix_nanos: 10,
                },
                dashboard: None,
                families: vec![family("a"), family("b")],
                series: Vec::new(),
                samples: Vec::new(),
                series_samples: Vec::new(),
                selected_series_keys: Vec::new(),
                families_next_cursor: Some("family-next".to_string()),
                series_next_cursor: None,
                selected_family: 0,
                selected_series: 0,
            }),
            Vec::new(),
        ),
    );

    assert_eq!(
        app.ops
            .metrics
            .families
            .iter()
            .map(|family| family.name.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    assert_eq!(
        app.ops.metrics.families_next_cursor.as_deref(),
        Some("family-next")
    );
    assert_eq!(app.ops.metrics.selected_family, 0);

    app.finish_metrics_refresh(
        3,
        TuiContextTaskResult::new(
            TuiContextId::new(9),
            Ok(MetricsRefreshPayload {
                capability: capability(),
                source: LocalMetricSource::Agents,
                mode: MetricsMode::Explore,
                load: MetricsLoad::AppendSeries,
                time_range: LocalMetricTimeRange {
                    from_unix_nanos: 0,
                    to_unix_nanos: 10,
                },
                dashboard: None,
                families: Vec::new(),
                series: vec![series("one"), series("two")],
                samples: Vec::new(),
                series_samples: Vec::new(),
                selected_series_keys: Vec::new(),
                families_next_cursor: None,
                series_next_cursor: Some("series-next".to_string()),
                selected_family: 0,
                selected_series: 0,
            }),
            Vec::new(),
        ),
    );

    assert_eq!(
        app.ops
            .metrics
            .series
            .iter()
            .map(|series| series.series_key.as_str())
            .collect::<Vec<_>>(),
        vec!["one", "two"]
    );
    assert_eq!(
        app.ops.metrics.series_next_cursor.as_deref(),
        Some("series-next")
    );
    assert_eq!(app.ops.metrics.selected_series, 1);
}

#[test]
fn empty_metrics_view_does_not_invent_focusable_series() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Metrics);
    render_app_text_at(&app, 120, 16);

    app.handle_key(key(KeyCode::Down));

    assert_eq!(app.ops.active_destination(), OpsDestination::Metrics);
    let frame = render_app_text_at(&app, 120, 16);
    assert!(!frame.contains("golem.agent.invocations"), "{frame}");
}

#[test]
fn ops_control_strips_and_compare_fields_are_pointer_addressable() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Oplog);
    render_app_text_at(&app, 160, 28);
    let entries = snapshot_region(
        &app,
        RegionKind::OpsControl {
            group: 0,
            choice: 1,
        },
    );
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            entries.x,
            entries.y,
        ),
        None,
    );
    assert_eq!(app.ops.oplog.representation, OplogRepresentation::Entries);

    app.ops.select_destination(OpsDestination::Metrics);
    render_app_text_at(&app, 160, 28);
    let explore = snapshot_region(
        &app,
        RegionKind::OpsControl {
            group: 0,
            choice: 1,
        },
    );
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            explore.x,
            explore.y,
        ),
        None,
    );
    assert_eq!(app.ops.metrics.mode, MetricsMode::Explore);
    render_app_text_at(&app, 160, 28);
    let server = snapshot_region(
        &app,
        RegionKind::OpsControl {
            group: 1,
            choice: 1,
        },
    );
    app.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), server.x, server.y),
        None,
    );
    assert_eq!(app.ops.metrics.source, LocalMetricSource::Services);

    app.ops.select_destination(OpsDestination::Configuration);
    render_app_text_at(&app, 160, 28);
    let account = snapshot_region(
        &app,
        RegionKind::OpsControl {
            group: 0,
            choice: 1,
        },
    );
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            account.x,
            account.y,
        ),
        None,
    );
    assert_eq!(app.ops.configuration.scope, ConfigurationScope::Account);

    app.ops.open_deployment_compare(1, 2);
    render_app_text_at(&app, 160, 28);
    let target = snapshot_region(
        &app,
        RegionKind::OpsControl {
            group: 0,
            choice: 1,
        },
    );
    app.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), target.x, target.y),
        None,
    );
    assert!(matches!(
        app.ops.current_route(),
        OpsRoute::DeploymentCompare(route)
            if route.focus == DeploymentCompareFocus::Target
    ));
}

#[test]
fn metrics_explore_lists_support_click_wheel_and_scrollbar_selection() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Metrics);
    app.ops.metrics.mode = MetricsMode::Explore;
    app.ops.metrics.families = (0..20)
        .map(|index| LocalMetricFamily {
            name: format!("family-{index:02}"),
            description: String::new(),
            unit: "1".to_string(),
            kind: LocalMetricKind::Counter,
            temporality: LocalMetricTemporality::Delta,
            category: "agent".to_string(),
            series_count: 20,
            latest_value: Some(index as f64),
            latest_unix_nanos: Some(index),
        })
        .collect();
    let series = || {
        (0..20)
            .map(|index| LocalMetricSeries {
                series_key: format!("series-{index:02}"),
                statistic: "value".to_string(),
                temporality: LocalMetricTemporality::Delta,
                attributes: BTreeMap::new(),
                environment_id: None,
                component_id: None,
                agent_id: Some(format!("agent-{index:02}")),
                agent_type: Some("Counter".to_string()),
                latest_value: Some(index as f64),
                latest_unix_nanos: Some(index),
            })
            .collect::<Vec<_>>()
    };
    app.ops.metrics.series = series();

    render_app_text_at(&app, 140, 28);
    let families = snapshot_region(&app, RegionKind::MetricsFamilies);
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            families.x,
            families.y.saturating_add(1),
        ),
        None,
    );
    assert_eq!(app.ops.metrics.focus, MetricsFocus::Families);
    assert_eq!(app.ops.metrics.selected_family, 1);

    app.ops.metrics.series = series();
    render_app_text_at(&app, 140, 28);
    let series_area = snapshot_region(&app, RegionKind::MetricsSeries);
    let toggle = snapshot_region(&app, RegionKind::MetricsSeriesToggle(1));
    app.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), toggle.x, toggle.y),
        None,
    );
    assert_eq!(app.ops.metrics.focus, MetricsFocus::Series);
    assert_eq!(app.ops.metrics.selected_series, 1);
    assert_eq!(
        app.ops.metrics.selected_series_keys,
        vec!["series-01".to_string()]
    );
    app.handle_mouse(
        mouse(MouseEventKind::ScrollDown, series_area.x, series_area.y),
        None,
    );
    assert_eq!(app.ops.metrics.selected_series, 4);

    let scrollbar = snapshot_region(&app, RegionKind::Scrollbar(ScrollbarTarget::MetricsSeries));
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            scrollbar.x,
            scrollbar.bottom().saturating_sub(1),
        ),
        None,
    );
    assert!(app.ops.metrics.selected_series >= 18);
}

#[test]
fn ops_destination_cycle_is_stable() {
    let mut app = test_app();
    assert_eq!(app.ops.active_destination().next(), OpsDestination::Oplog);
    app.ops.select_destination(OpsDestination::Configuration);
    assert_eq!(
        app.ops.active_destination().next(),
        OpsDestination::Overview
    );
    assert_eq!(
        app.ops.active_destination().previous(),
        OpsDestination::Deployments
    );
}

#[test]
fn configuration_render_as_kind_items_and_safe_details_at_all_sizes() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Configuration);
    let context_id = TuiContextId::new(7);
    let (generation, scope, kind) = app.ops.configuration.begin_load(context_id);
    app.ops.configuration.finish(
        generation,
        context_id,
        Ok(ConfigurationRefreshPayload {
            scope,
            kind,
            rows: vec![configuration::ConfigurationRow {
                name: "/payments/token".to_string(),
                summary: "revision 7".to_string(),
                fields: vec![configuration::ConfigurationField {
                    label: "Value".to_string(),
                    value: "Masked".to_string(),
                }],
            }],
        }),
    );

    let frame = render_app_text_at(&app, 120, 30);
    assert!(
        frame.contains("Scope  [Environment] Account Server"),
        "{frame}"
    );
    assert!(frame.contains("Secrets"), "{frame}");
    assert!(frame.contains("/payments/token"), "{frame}");
    assert!(frame.contains("revision 7"), "{frame}");

    for (scope, expected) in [
        (ConfigurationScope::Environment, "[Environment]"),
        (ConfigurationScope::Account, "[Account]"),
        (ConfigurationScope::Server, "[Server]"),
    ] {
        app.ops.configuration.select_scope(scope);
        if !app
            .ops
            .configuration
            .is_loaded(app.ops.configuration.selected_kind())
        {
            let (generation, scope, kind) = app.ops.configuration.begin_load(context_id);
            app.ops.configuration.finish(
                generation,
                context_id,
                Ok(ConfigurationRefreshPayload {
                    scope,
                    kind,
                    rows: vec![configuration::ConfigurationRow {
                        name: expected.to_string(),
                        summary: "typed projection".to_string(),
                        fields: vec![configuration::ConfigurationField {
                            label: "Status".to_string(),
                            value: "available".to_string(),
                        }],
                    }],
                }),
            );
        }
        let frame = render_app_text_at(&app, 120, 30);
        assert!(frame.contains(expected), "{frame}");
        for (width, height) in [(100, 12), (60, 18), (24, 8), (1, 1)] {
            render_app_text_at(&app, width, height);
        }
    }
}

#[test]
fn configuration_keys_switch_scopes_and_cycle_all_three_panes() {
    let mut app = test_app();
    app.active_workspace = Workspace::Ops;
    app.ops.select_destination(OpsDestination::Configuration);

    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.ops.configuration.scope, ConfigurationScope::Account);
    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.ops.configuration.scope, ConfigurationScope::Environment);

    assert_eq!(
        app.ops.configuration.focus(),
        configuration::ConfigurationFocus::Kinds
    );
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(
        app.ops.configuration.focus(),
        configuration::ConfigurationFocus::Items
    );
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(
        app.ops.configuration.focus(),
        configuration::ConfigurationFocus::Details
    );
    app.handle_key(key(KeyCode::BackTab));
    assert_eq!(
        app.ops.configuration.focus(),
        configuration::ConfigurationFocus::Items
    );
}

#[test]
fn configuration_panes_support_click_wheel_and_scrollbar_interaction() {
    let mut app = test_app();
    app.active_workspace = Workspace::Ops;
    app.ops.select_destination(OpsDestination::Configuration);
    let context_id = TuiContextId::new(7);
    let (generation, scope, kind) = app.ops.configuration.begin_load(context_id);
    app.ops.configuration.finish(
        generation,
        context_id,
        Ok(ConfigurationRefreshPayload {
            scope,
            kind,
            rows: (0..40)
                .map(|index| configuration::ConfigurationRow {
                    name: format!("secret-{index:02}"),
                    summary: "masked".to_string(),
                    fields: (0..20)
                        .map(|field| configuration::ConfigurationField {
                            label: format!("Field {field:02}"),
                            value: format!("value-{index:02}-{field:02}"),
                        })
                        .collect(),
                })
                .collect(),
        }),
    );

    render_app_text_at(&app, 140, 28);
    let items = snapshot_region(&app, RegionKind::ResourceItems);
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            items.x,
            items.y.saturating_add(1),
        ),
        None,
    );
    assert_eq!(
        app.ops.configuration.focus(),
        configuration::ConfigurationFocus::Items
    );
    assert_eq!(app.ops.configuration.selected_row_index(), 1);
    app.handle_mouse(mouse(MouseEventKind::ScrollDown, items.x, items.y), None);
    assert_eq!(app.ops.configuration.selected_row_index(), 4);

    let item_scrollbar =
        snapshot_region(&app, RegionKind::Scrollbar(ScrollbarTarget::ResourceItems));
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            item_scrollbar.x,
            item_scrollbar.bottom().saturating_sub(1),
        ),
        None,
    );
    assert!(app.ops.configuration.selected_row_index() >= 38);

    render_app_text_at(&app, 140, 28);
    let details = snapshot_region(&app, RegionKind::ResourceDetails);
    app.handle_mouse(
        mouse(MouseEventKind::ScrollDown, details.x, details.y),
        None,
    );
    assert_eq!(
        app.ops.configuration.focus(),
        configuration::ConfigurationFocus::Details
    );
    assert!(app.ops.configuration.details_scroll() > 0);
    let details_scrollbar = snapshot_region(
        &app,
        RegionKind::Scrollbar(ScrollbarTarget::ResourceDetails),
    );
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            details_scrollbar.x,
            details_scrollbar.bottom().saturating_sub(1),
        ),
        None,
    );
    assert_eq!(
        app.ops.configuration.details_scroll() as usize,
        app.ops.configuration.details_max_scroll()
    );

    render_app_text_at(&app, 140, 28);
    let kinds = snapshot_region(&app, RegionKind::ResourceKinds);
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            kinds.x,
            kinds.y.saturating_add(1),
        ),
        None,
    );
    assert_eq!(
        app.ops.configuration.focus(),
        configuration::ConfigurationFocus::Kinds
    );
    assert_eq!(app.ops.configuration.selected_kind_index(), 1);
}

#[test]
fn stream_renders_typed_events_and_background_unread_state_responsively() {
    let mut app = test_app();
    let target = AgentIdentity {
        component: "cart".to_string(),
        agent_id: "CartAgent(\"one\")".to_string(),
    };
    app.ops.open_stream(target.clone());
    app.ops.stream.target = Some(target);
    app.ops.stream.status = StreamStatus::Connected;
    app.ops.stream.apply_message(
        0,
        stream::StreamMessage::Item(AgentStreamItem::PluginError {
            timestamp: golem_common::model::Timestamp::now_utc(),
            plugin_name: "demo-plugin".to_string(),
            message: "plugin failed".to_string(),
        }),
        true,
    );
    app.ops.stream.apply_message(
        0,
        stream::StreamMessage::Item(AgentStreamItem::SnapshotRecoverySucceeded {
            timestamp: golem_common::model::Timestamp::now_utc(),
            snapshot_index: 42,
        }),
        false,
    );

    let frame = render_app_text_at(&app, 120, 28);
    assert!(frame.contains("[Connected]"), "{frame}");
    assert!(frame.contains("1 unread"), "{frame}");
    assert!(frame.contains("PLUGIN"), "{frame}");
    assert!(frame.contains("demo-plugin · plugin failed"), "{frame}");
    assert!(frame.contains("RECOVER"), "{frame}");
    assert!(frame.contains("oplog index 42"), "{frame}");

    for (width, height) in [(60, 18), (24, 8), (1, 1)] {
        render_app_text_at(&app, width, height);
    }
}

#[test]
fn stream_scrollbar_and_destination_switch_preserve_the_session() {
    let mut app = test_app();
    let target = AgentIdentity {
        component: "cart".to_string(),
        agent_id: "CartAgent(\"one\")".to_string(),
    };
    app.ops.open_stream(target.clone());
    app.ops.stream.target = Some(target.clone());
    app.ops.stream.status = StreamStatus::Connected;
    for index in 0..40 {
        app.ops.stream.apply_message(
            0,
            stream::StreamMessage::Item(AgentStreamItem::Stdout {
                timestamp: golem_common::model::Timestamp::from(index),
                message: format!("event {index}"),
            }),
            true,
        );
    }
    render_app_text_at(&app, 80, 14);
    let scrollbar = snapshot_region(&app, RegionKind::Scrollbar(ScrollbarTarget::OpsStream));
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            scrollbar.x,
            scrollbar.y,
        ),
        None,
    );
    assert!(!app.ops.stream.follow);
    assert!(app.ops.stream.scroll_from_end > 0);

    app.select_ops_destination(OpsDestination::Agents, None);
    assert_eq!(app.ops.stream.status, StreamStatus::Connected);
    assert_eq!(app.ops.stream.target, Some(target));
}

#[test]
fn oplog_representation_switches_between_grouped_and_entries() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    app.ops.select_destination(OpsDestination::Oplog);

    app.set_oplog_representation(OplogRepresentation::Entries, None);

    assert_eq!(app.ops.oplog.representation, OplogRepresentation::Entries);
    assert!(!app.ops.oplog.loading);
}

#[test]
fn oplog_typed_groups_progress_and_details_render_responsively() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Oplog);
    app.ops.oplog.agents = vec![OplogAgent {
        component: "cart".to_string(),
        agent_id: "cart-1".to_string(),
    }];
    let entry = |index, kind: &str| oplog::OplogEntry {
        component: "cart".to_string(),
        agent_id: "cart-1".to_string(),
        presentation: crate::model::agent::oplog::OplogEntryPresentation {
            index,
            timestamp: golem_common::model::Timestamp::from(index),
            kind: kind.to_string(),
            group: Some(crate::model::agent::oplog::OplogEntryGroupKey::OplogIndex(
                7,
            )),
            detail: serde_json::json!({"type": kind, "index": index}),
            attribution: None,
            entry: None,
            search_text: std::sync::OnceLock::new(),
        },
    };
    app.ops.oplog.entries = vec![entry(9, "End"), entry(7, "Start")];
    app.ops.oplog.progress = vec![oplog::OplogAgentProgress {
        agent: app.ops.oplog.agents[0].clone(),
        next: Some(golem_common::model::oplog::OplogCursor {
            next_oplog_index: 10,
            current_component_revision: 1,
            query_hash: String::new(),
        }),
        scanned_through_index: Some(9),
        last_index: 20,
        oldest_loaded_index: Some(7),
        has_more: true,
        scan_limit_reached: true,
    }];
    app.ops.oplog.paused = true;

    let grouped = render_app_text_at(&app, 120, 28);
    assert!(grouped.contains("Scan #9/#20   bounded"), "{grouped}");
    assert!(grouped.contains("#00007"), "{grouped}");
    assert!(grouped.contains("End → Start · 2×"), "{grouped}");

    app.ops.oplog.representation = OplogRepresentation::Entries;
    let entries = render_app_text_at(&app, 120, 28);
    assert!(entries.contains("#00009"), "{entries}");
    assert!(entries.contains("\"type\": \"End\""), "{entries}");

    app.handle_key(modified_key(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert_eq!(app.ops.oplog.order, OplogOrder::Oldest);
    assert_eq!(app.ops.oplog.entries[0].presentation.index, 7);
    assert_eq!(
        app.ops.oplog.entries[app.ops.oplog.selected]
            .presentation
            .index,
        9
    );

    for (width, height) in [(60, 18), (24, 8), (1, 1)] {
        render_app_text_at(&app, width, height);
    }
}

#[test]
fn oplog_master_details_share_focus_scrolling_and_pointer_ownership() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Oplog);
    app.ops.oplog.representation = OplogRepresentation::Entries;
    app.ops.oplog.entries = sample_oplog_entries(40);

    let frame = render_app_text_at(&app, 120, 20);
    assert!(frame.contains("Entries"), "{frame}");
    assert!(frame.contains("Entry details"), "{frame}");
    assert!(app.geometry.region(RegionKind::OpsDetailsSplit).is_some());

    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.ops.oplog.focus, OplogFocus::Details);
    app.handle_key(key(KeyCode::PageDown));
    assert!(app.ops.oplog.details_scroll > 0);

    let details = snapshot_region(&app, RegionKind::OpsDetails);
    let before_wheel = app.ops.oplog.details_scroll;
    app.handle_mouse(
        mouse(
            MouseEventKind::ScrollDown,
            details.x.saturating_add(2),
            details.y.saturating_add(2),
        ),
        None,
    );
    assert!(app.ops.oplog.details_scroll >= before_wheel);

    let scrollbar = snapshot_region(&app, RegionKind::Scrollbar(ScrollbarTarget::OpsDetails));
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            scrollbar.x,
            scrollbar.bottom().saturating_sub(1),
        ),
        None,
    );
    assert_eq!(app.ops.oplog.focus, OplogFocus::Details);
    assert!(app.ops.oplog.details_scroll > 0);
}

#[test]
fn oplog_row_click_preserves_the_visible_window() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Oplog);
    app.ops.oplog.representation = OplogRepresentation::Entries;
    app.ops.oplog.entries = sample_oplog_entries(40);
    render_app_text_at(&app, 120, 18);
    app.move_oplog_selection_by(15, true);
    render_app_text_at(&app, 120, 18);
    let first = app.ops.oplog.list_first_visible.get();
    assert!(first > 0);
    let list = snapshot_region(&app, RegionKind::OpsList);

    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            list.x.saturating_add(3),
            list.y.saturating_add(2),
        ),
        None,
    );
    render_app_text_at(&app, 120, 18);

    assert_eq!(app.ops.oplog.selected, first + 1);
    assert_eq!(app.ops.oplog.list_first_visible.get(), first);
    assert_eq!(app.ops.oplog.focus, OplogFocus::List);
}

#[test]
fn oplog_details_collapse_and_layout_controls_follow_shared_ops_rules() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Oplog);
    app.ops.oplog.entries = sample_oplog_entries(3);

    let narrow = render_app_text_at(&app, 55, 22);
    assert!(narrow.contains("Journal"), "{narrow}");
    assert!(app.geometry.region(RegionKind::OpsDetails).is_none());
    assert!(app.geometry.region(RegionKind::OpsDetailsSplit).is_none());

    render_app_text_at(&app, 120, 30);
    let old_ratio = app
        .layout
        .ops_panes(layout::OpsLayoutId::Oplog)
        .primary_ratio;
    app.mode.replace(InteractionMode::Layout);
    app.handle_key(key(KeyCode::Right));
    assert!(
        app.layout
            .ops_panes(layout::OpsLayoutId::Oplog)
            .primary_ratio
            > old_ratio
    );
    app.handle_key(key(KeyCode::Char('d')));
    assert!(!app.ops.oplog.details_visible);
    render_app_text_at(&app, 120, 30);
    assert!(app.geometry.region(RegionKind::OpsDetails).is_none());
}

#[test]
fn oplog_server_search_edits_a_draft_and_enter_applies_it() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    let agent = AgentIdentity {
        component: "cart".to_string(),
        agent_id: "cart-1".to_string(),
    };
    app.ops.open_oplog(OplogRoute {
        agents: vec![agent.clone()],
        focus: Some(OplogEntryIdentity { agent, index: 73 }),
        from_unix_nanos: None,
        to_unix_nanos: None,
    });
    app.handle_key(modified_key(KeyCode::Char('s'), KeyModifiers::CONTROL));

    for character in "failed invocation".chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }
    assert_eq!(app.mode, InteractionMode::OplogFilter);
    assert_eq!(app.ops.oplog.query, "failed invocation");
    assert!(app.ops.oplog.applied_query.text.is_empty());

    app.handle_key(key(KeyCode::Enter));

    assert_eq!(app.mode, InteractionMode::Normal);
    assert_eq!(app.ops.oplog.applied_query.text, "failed invocation");
    assert!(
        app.ops
            .current_oplog()
            .is_some_and(|route| route.focus.is_none())
    );
    let frame = render_app_text_at(&app, 120, 28);
    assert!(frame.contains("failed invocation"), "{frame}");
    assert!(frame.contains("applied"), "{frame}");
}

#[test]
fn active_search_surfaces_show_a_native_cursor() {
    let assert_cursor = |app: &TuiApp| {
        let (_, cursor) = render_app_text_and_cursor(app);
        let buffer = render_app_buffer_at(app, 100, 24);
        assert_ne!((cursor.x, cursor.y), (0, 0));
        assert_eq!(buffer[(cursor.x, cursor.y)].bg, theme().input_background);
    };

    let mut palette = test_app();
    palette.handle_key(modified_key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert_cursor(&palette);

    let mut agents = test_app();
    agents.ops.agents.agents = sample_agents();
    agents.handle_key(key(KeyCode::Char('c')));
    assert_cursor(&agents);

    let mut dataset = test_app();
    dataset.ops.agents.agents = sample_agents();
    dataset.handle_key(modified_key(KeyCode::Char('f'), KeyModifiers::CONTROL));
    assert_cursor(&dataset);

    let mut oplog = test_app();
    oplog.ops.select_destination(OpsDestination::Oplog);
    oplog.handle_key(key(KeyCode::Char('f')));
    assert_cursor(&oplog);
}

#[test]
fn escape_discards_the_oplog_search_draft() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Oplog);
    app.ops.oplog.applied_query.text = "applied".to_string();
    app.ops.oplog.query = "applied".to_string();
    app.ops.oplog.input_kind = OplogInputKind::Server;

    app.handle_key(key(KeyCode::Char('!')));
    assert_eq!(app.mode, InteractionMode::OplogFilter);
    assert_eq!(app.ops.oplog.query, "applied!");

    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.mode, InteractionMode::Normal);
    assert_eq!(app.ops.oplog.query, "applied");
}

#[test]
fn oplog_plain_text_filters_only_the_loaded_entries_by_default() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Oplog);
    app.ops.oplog.entries = sample_oplog_entries(3);

    for character in "cart-01".chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }

    assert_eq!(app.ops.oplog.input_kind, OplogInputKind::Loaded);
    assert_eq!(app.ops.oplog.loaded_filter, "cart-01");
    assert!(app.ops.oplog.applied_query.text.is_empty());
    assert_eq!(app.oplog_visible_len(), 1);
    let frame = render_app_text_at(&app, 120, 28);
    assert!(frame.contains("Matches 1/3 loaded"), "{frame}");
    assert!(frame.contains("loaded only"), "{frame}");
}

#[test]
fn oplog_identity_density_adapts_to_single_and_multi_agent_scopes() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Oplog);
    app.ops.oplog.details_visible = false;
    let long_id =
        "CheckoutAgent(\"tenant-with-a-very-long-prefix/order-with-a-distinct-tail-9472\")";
    let mut first = sample_oplog_entries(1).remove(0);
    first.component = "checkout".to_string();
    first.agent_id = long_id.to_string();
    app.ops.oplog.agents = vec![OplogAgent {
        component: first.component.clone(),
        agent_id: first.agent_id.clone(),
    }];
    app.ops.oplog.entries = vec![first.clone()];

    let single = render_app_text_at(&app, 140, 24);
    assert!(!single.contains(long_id), "{single}");
    assert!(single.contains("…"), "{single}");

    let mut second = first;
    second.agent_id =
        "CheckoutAgent(\"tenant-with-a-very-long-prefix/order-with-a-distinct-tail-1188\")"
            .to_string();
    second.presentation.index = 2;
    app.ops.oplog.agents.push(OplogAgent {
        component: second.component.clone(),
        agent_id: second.agent_id.clone(),
    });
    app.ops.oplog.entries.push(second);

    let multi = render_app_text_at(&app, 140, 24);
    assert!(multi.contains("2 Agents"), "{multi}");
    assert!(multi.contains("…"), "{multi}");
    assert!(multi.contains("9472\")"), "{multi}");
    assert!(multi.contains("1188\")"), "{multi}");
}

#[test]
fn oplog_loaded_map_moves_the_visible_selection() {
    let mut app = test_app();
    app.ops.select_destination(OpsDestination::Oplog);
    app.ops.oplog.entries = sample_oplog_entries(12);

    render_app_text_at(&app, 120, 24);
    let map = snapshot_region(&app, RegionKind::OplogMap);
    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            map.right().saturating_sub(1),
            map.y,
        ),
        None,
    );

    assert_eq!(app.ops.oplog.selected, 11);
    assert_eq!(app.ops.oplog.focus, OplogFocus::List);
}

#[test]
async fn stopping_oplog_aborts_the_active_query_task() {
    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let mut app = test_app();
    let dropped = Arc::new(AtomicBool::new(false));
    let guard = DropFlag(dropped.clone());
    app.ops.oplog.task = Some(tokio::spawn(async move {
        let _guard = guard;
        std::future::pending::<()>().await;
    }));
    app.ops.oplog.loading = true;

    app.stop_oplog();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !dropped.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("aborted query task should be dropped");

    assert!(!app.ops.oplog.loading);
    assert!(app.ops.oplog.stopped);
}

#[test]
fn explicit_agent_selection_survives_filter_changes() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();

    app.handle_key(modified_key(KeyCode::Char(' '), KeyModifiers::CONTROL));
    assert!(app.ops.agents.included.contains(&AgentIdentity {
        component: "cart".to_string(),
        agent_id: "cart-1".to_string(),
    }));

    app.mode.replace(InteractionMode::AgentFilter);
    for character in "order".chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(modified_key(KeyCode::Char(' '), KeyModifiers::CONTROL));

    assert_eq!(app.ops.agents.included.len(), 2);
    assert!(app.ops.agents.included.contains(&AgentIdentity {
        component: "orders".to_string(),
        agent_id: "order-1".to_string(),
    }));
}

#[test]
fn column_chooser_applies_only_on_confirmation() {
    let mut app = test_app();

    app.execute_action(ActionId::OpenAgentColumns, None);
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Char(' ')));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.ops.agents.table.column_visible("key"));

    app.execute_action(ActionId::OpenAgentColumns, None);
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Char(' ')));
    app.handle_key(key(KeyCode::Enter));
    assert!(!app.ops.agents.table.column_visible("key"));
}

#[test]
fn failed_refresh_keeps_stale_agents_visible() {
    let mut app = test_app();
    app.ops.agents.agents = sample_agents();
    app.ops.agents.last_error = Some("server unavailable".to_string());

    let frame = render_app_text_at(&app, 120, 30);

    assert!(
        frame.contains("showing the last successful result"),
        "{frame}"
    );
    assert!(frame.contains("cart-1"), "{frame}");
}

#[test]
fn ops_shell_renders_at_supported_extremes() {
    let app = test_app();

    for (width, height) in [(160, 40), (100, 8), (32, 24), (12, 4), (1, 1)] {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            render_app_text_at(&app, width, height)
        }));
        assert!(result.is_ok(), "Ops shell panicked at {width}x{height}");
    }
}

#[test]
fn agent_mode_cycles_and_preserves_filter() {
    let mut app = test_app();
    app.active_workspace = Workspace::Ops;
    app.ops.agents.query = "cart".to_string();
    app.ops.agents.selected = 3;

    app.execute_action(ActionId::CycleAgentMode, None);

    assert_eq!(app.ops.agents.mode, AgentModeFilter::Ephemeral);
    assert_eq!(app.ops.agents.query, "cart");
    assert_eq!(app.ops.agents.selected, 0);
    let frame = render_app_text_at(&app, 120, 30);
    assert!(frame.contains("Mode  ephemeral"), "{frame}");
}

#[test]
fn agent_mode_maps_to_worker_list_mode() {
    assert_eq!(
        AgentModeFilter::Durable.agent_list_mode(),
        AgentListMode::Durable
    );
    assert_eq!(
        AgentModeFilter::Ephemeral.agent_list_mode(),
        AgentListMode::Ephemeral
    );
    assert_eq!(AgentModeFilter::All.agent_list_mode(), AgentListMode::All);
}

#[test]
fn agent_details_panel_toggles() {
    let mut app = test_app();
    app.active_workspace = Workspace::Ops;
    app.ops.agents.agents = sample_agents();

    let frame = render_app_text(&app);
    assert!(frame.contains("Details"), "{frame}");

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('l')));
    app.handle_key(key(KeyCode::Char('d')));
    app.handle_key(key(KeyCode::Enter));
    let frame = render_app_text(&app);
    assert!(!frame.contains("( Details )"), "{frame}");
}

#[test]
fn enter_opens_agent_actions_and_escape_closes_them() {
    let mut app = test_app();
    app.active_workspace = Workspace::Ops;
    app.ops.agents.agents = sample_agents();

    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.mode, InteractionMode::AgentActions);
    assert_eq!(
        app.agent_actions
            .as_ref()
            .expect("agent actions should open")
            .identity,
        AgentIdentity {
            component: "cart".to_string(),
            agent_id: "cart-1".to_string(),
        }
    );

    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.mode, InteractionMode::Normal);
    assert!(app.agent_actions.is_none());
    assert_eq!(app.ops.current_route(), &OpsRoute::Root);
}

#[test]
fn narrow_agent_view_keeps_keyboard_focus_on_the_visible_list() {
    let mut app = test_app();
    app.active_workspace = Workspace::Ops;
    app.ops.agents.agents = sample_agents();
    app.ops.agents.focus = AgentOverviewFocus::Details;

    render_app_text_at(&app, 60, 24);

    assert!(!app.agent_details_open());
    assert!(app.agent_list_focused());
}

#[test]
fn typed_agent_metadata_maps_to_agent_list_item() {
    let response = sample_agents_metadata_response(vec![sample_agent_metadata_view(
        "cart",
        "CartAgent(\"cart-1\")",
        golem_common::model::AgentStatus::Running,
    )]);

    let items = agents::items_from_metadata_response(response);

    assert_eq!(items[0].agent_id, "e97d5add-7699-57f2-b744-40414108d97d");
    assert_eq!(items[0].component.as_deref(), Some("cart"));
    assert_eq!(items[0].agent_type.as_deref(), Some("CartAgent"));
    assert_eq!(items[0].revision, "1");
    assert_eq!(items[0].pending, "0");
    assert_eq!(items[0].created_at, "2024-01-01T00:00:00.000Z");
    assert_eq!(items[0].status, AgentStatus::Running);
    assert_eq!(
        items[0].raw["agentId"],
        "e97d5add-7699-57f2-b744-40414108d97d"
    );
    assert_eq!(items[0].raw["agentKey"], "CartAgent(\"cart-1\")");
    assert_eq!(items[0].agent_key.as_deref(), Some("CartAgent(\"cart-1\")"));
}

#[test]
fn agent_refresh_result_updates_agents() {
    let mut app = test_app();
    let (tx, _rx) = test_event_channel();
    app.ops.agents.refresh_generation = 1;
    app.ops.agents.refresh_context_id = Some(TuiContextId::new(1));
    app.ops.agents.refresh_running = true;

    app.handle_event(
        TuiEvent::Ops(OpsEvent::AgentRefreshFinished {
            generation: 1,
            append: false,
            result: agent_refresh_success(
                1,
                sample_agents_metadata_response(vec![sample_agent_metadata_view(
                    "cart",
                    "cart-1",
                    golem_common::model::AgentStatus::Idle,
                )]),
            ),
        }),
        &tx,
    );

    assert!(!app.ops.agents.refresh_running);
    assert_eq!(app.ops.agents.agents.len(), 1);
    assert_eq!(
        app.ops.agents.agents[0].agent_id,
        "e88dd7c5-72ef-5d84-88eb-b6255a6edf25"
    );
}

#[test]
fn agent_refresh_append_deduplicates_rows_and_advances_page_depth() {
    let mut app = test_app();
    let (tx, _rx) = test_event_channel();
    app.ops.agents.agents = vec![agents::item_from_metadata(sample_agent_metadata_view(
        "cart",
        "cart-1",
        AgentStatus::Idle,
    ))];
    app.ops.agents.refresh_generation = 2;
    app.ops.agents.refresh_context_id = Some(TuiContextId::new(1));
    app.ops.agents.refresh_running = true;

    app.handle_event(
        TuiEvent::Ops(OpsEvent::AgentRefreshFinished {
            generation: 2,
            append: true,
            result: agent_refresh_success(
                1,
                sample_agents_metadata_response(vec![
                    sample_agent_metadata_view("cart", "cart-1", AgentStatus::Idle),
                    sample_agent_metadata_view("cart", "cart-2", AgentStatus::Running),
                ]),
            ),
        }),
        &tx,
    );

    assert_eq!(app.ops.agents.agents.len(), 2);
    assert_eq!(app.ops.agents.paging.loaded_depth(), 2);
    assert!(!app.ops.agents.has_more());
}

#[test]
fn stale_agent_refresh_context_is_ignored() {
    let mut app = test_app();
    let (tx, _rx) = test_event_channel();
    app.ops.agents.refresh_generation = 1;
    app.ops.agents.refresh_context_id = Some(TuiContextId::new(1));
    app.ops.agents.refresh_running = true;

    app.handle_event(
        TuiEvent::Ops(OpsEvent::AgentRefreshFinished {
            generation: 1,
            append: false,
            result: agent_refresh_success(
                2,
                sample_agents_metadata_response(vec![sample_agent_metadata_view(
                    "cart",
                    "cart-1",
                    golem_common::model::AgentStatus::Idle,
                )]),
            ),
        }),
        &tx,
    );

    assert!(app.ops.agents.refresh_running);
    assert!(app.ops.agents.agents.is_empty());
}

#[test]
fn stale_ops_environment_refresh_is_ignored() {
    let mut app = test_app();
    app.ops.environment.generation = 2;
    app.ops.environment.context_id = Some(TuiContextId::new(7));
    app.ops.environment.loading = true;
    app.ops.environment.snapshot = Some(sample_ops_environment_snapshot("current"));

    app.finish_ops_environment_refresh(
        1,
        TuiContextTaskResult::new(
            TuiContextId::new(7),
            Ok(sample_ops_environment_snapshot("stale")),
            Vec::new(),
        ),
    );

    assert!(app.ops.environment.loading);
    assert_eq!(
        app.ops
            .environment
            .snapshot
            .as_ref()
            .expect("retained snapshot")
            .deployment
            .as_ref()
            .expect("retained deployment")
            .deployment_revision,
        "current"
    );
}

#[test]
fn failed_ops_environment_refresh_keeps_last_successful_snapshot() {
    let mut app = test_app();
    app.ops.environment.generation = 3;
    app.ops.environment.context_id = Some(TuiContextId::new(7));
    app.ops.environment.loading = true;
    app.ops.environment.snapshot = Some(sample_ops_environment_snapshot("current"));

    app.finish_ops_environment_refresh(
        3,
        TuiContextTaskResult::new(
            TuiContextId::new(7),
            Err("\u{1b}[31mserver unavailable\u{1b}[0m".to_string()),
            vec!["\u{1b}[33mcaptured detail\u{1b}[0m".to_string()],
        ),
    );

    assert!(!app.ops.environment.loading);
    assert_eq!(
        app.ops
            .environment
            .snapshot
            .as_ref()
            .expect("retained snapshot")
            .deployment
            .as_ref()
            .expect("retained deployment")
            .deployment_revision,
        "current"
    );
    let error = app.ops.environment.error.as_deref().expect("refresh error");
    assert!(error.contains("server unavailable"), "{error}");
    assert!(error.contains("captured detail"), "{error}");
    assert!(!error.contains('\u{1b}'), "{error:?}");
}

#[test]
fn agent_refresh_error_sets_error_state_with_logs() {
    let mut app = test_app();
    let (tx, _rx) = test_event_channel();
    app.ops.agents.refresh_generation = 1;
    app.ops.agents.refresh_context_id = Some(TuiContextId::new(1));
    app.ops.agents.refresh_running = true;

    app.handle_event(
        TuiEvent::Ops(OpsEvent::AgentRefreshFinished {
            generation: 1,
            append: false,
            result: TuiContextTaskResult::new(
                TuiContextId::new(1),
                Err("\u{1b}[31mrefresh failed\u{1b}[0m".to_string()),
                vec!["\u{1b}[33mcaptured log\u{1b}[0m".to_string()],
            ),
        }),
        &tx,
    );

    assert!(!app.ops.agents.refresh_running);
    assert_eq!(
        app.ops.agents.last_error.as_deref(),
        Some("refresh failed\ncaptured log")
    );
}

#[test]
fn filters_palette() {
    let mut app = test_app();

    app.handle_key(modified_key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    for character in "agent".chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }
    let frame = render_app_text(&app);

    assert!(frame.contains("› agent"), "{frame}");
    assert!(frame.contains("Refresh Agents"), "{frame}");
}

#[test]
fn palette_scope_switch_preserves_query() {
    let mut app = test_app();
    app.open_palette(PaletteScope::All);
    for character in "agent".chars() {
        app.handle_palette_key(key(KeyCode::Char(character)), None);
    }

    app.handle_palette_key(key(KeyCode::Right), None);

    assert_eq!(app.mode, InteractionMode::Palette);
    assert_eq!(app.palette.scope, PaletteScope::Context);
    assert_eq!(app.palette.query, "agent");

    app.handle_palette_key(key(KeyCode::Left), None);
    assert_eq!(app.palette.scope, PaletteScope::All);
    assert_eq!(app.palette.query, "agent");
}

#[test]
fn palette_scope_tabs_are_mouse_selectable() {
    let mut app = test_app();
    app.open_palette(PaletteScope::All);
    render_app_text_at(&app, 120, 32);
    let context = snapshot_region(&app, RegionKind::PaletteContext);

    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            context.x,
            context.y,
        ),
        None,
    );

    assert_eq!(app.palette.scope, PaletteScope::Context);
    assert_eq!(app.mode, InteractionMode::Palette);
}

#[test]
fn command_palette_remembers_scope_for_the_tui_session() {
    let mut app = test_app();
    app.open_palette(PaletteScope::Context);
    app.handle_palette_key(key(KeyCode::Esc), None);

    app.handle_key(modified_key(KeyCode::Char('p'), KeyModifiers::CONTROL));

    assert_eq!(app.mode, InteractionMode::Palette);
    assert_eq!(app.palette.scope, PaletteScope::Context);

    app.handle_palette_key(key(KeyCode::Esc), None);
    app.palette.scope = PaletteScope::All;
    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('a')));

    assert_eq!(app.mode, InteractionMode::Palette);
    assert_eq!(app.palette.scope, PaletteScope::Context);
}

#[test]
fn palette_ranking_prefers_exact_and_path_labels_in_registry_order() {
    let app = test_app();
    let matches = ranked_palette_actions("ops", PaletteScope::All, &app);
    let ids = matches
        .iter()
        .map(|matched| matched.action.id)
        .collect::<Vec<_>>();

    assert_eq!(ids.first(), Some(&ActionId::SelectOps));
    assert_eq!(
        &ids[1..5],
        &[
            ActionId::SelectOpsOverview,
            ActionId::SelectOpsAgents,
            ActionId::SelectOpsOplog,
            ActionId::SelectOpsStream,
        ]
    );
    assert_eq!(matches[0].rank, 0);
    assert!(matches[1..5].iter().all(|matched| matched.rank == 1));
}

#[test]
fn typed_palette_matches_are_visually_highlighted() {
    let mut app = test_app();
    app.open_palette(PaletteScope::All);
    for character in "ops".chars() {
        app.handle_palette_key(key(KeyCode::Char(character)), None);
    }

    let buffer = render_app_buffer_at(&app, 120, 32);
    let visual = theme();
    assert!(
        (0..buffer.area.height)
            .any(|y| (0..buffer.area.width)
                .any(|x| buffer[(x, y)].bg == visual.search_match_background)),
        "expected visible palette match highlighting"
    );
}

#[test]
fn command_palette_uses_compact_visible_metadata() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;
    app.dev_focus = DevView::Server;
    app.open_palette(PaletteScope::All);

    let frame = render_app_text_at(&app, 140, 40);

    assert!(frame.contains("Move Current View to Main"), "{frame}");
    assert!(
        frame.contains("Promote without hiding other views"),
        "{frame}"
    );
    assert!(!frame.contains("read-only"), "{frame}");
    assert!(!frame.contains("target:"), "{frame}");
    assert!(!frame.contains("TUI session"), "{frame}");
}

#[test]
fn leader_replaces_every_footer_shortcut_row() {
    let mut app = test_app();
    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));

    let frame = render_app_text_at(&app, 120, 30);

    assert!(frame.contains("Workspaces"), "{frame}");
    assert!(!frame.contains("ctrl+p"), "{frame}");
    assert!(!frame.contains("ctrl+h"), "{frame}");
}

#[test]
fn executes_palette_view_action() {
    let mut app = test_app();

    app.handle_key(modified_key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    for character in "ops / oplog".chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }
    app.handle_key(key(KeyCode::Enter));

    let frame = render_app_text(&app);
    assert_eq!(app.ops.active_destination(), OpsDestination::Oplog);
    assert!(frame.contains("View  [Grouped] Entries"), "{frame}");
    assert!(frame.contains("Oplog has no Agent scope"), "{frame}");
    assert!(!frame.contains("[ Commands ]"), "{frame}");
}

#[test]
fn opens_help() {
    let mut app = test_app();

    app.handle_key(modified_key(KeyCode::Char('h'), KeyModifiers::CONTROL));
    let frame = render_app_text(&app);

    assert!(frame.contains("Keyboard Shortcuts"), "{frame}");
    assert!(frame.contains("ctrl+p"), "{frame}");
}

#[test]
fn help_scrolls_with_keyboard_and_mouse_while_its_footer_stays_visible() {
    let mut app = test_app();
    app.open_help();
    let frame = render_app_text_at(&app, 80, 16);
    assert!(app.help_content_height.get() > app.help_viewport_height.get());
    assert!(frame.contains("esc Close"), "{frame}");

    app.handle_key(key(KeyCode::PageDown));
    let after_key = app.help_scroll;
    assert!(after_key > 0);
    app.handle_mouse(mouse(MouseEventKind::ScrollDown, 40, 8), None);
    assert!(app.help_scroll >= after_key);

    let frame = render_app_text_at(&app, 80, 16);
    assert!(frame.contains("esc Close"), "{frame}");
}

#[test]
fn global_help_explains_the_shell_and_current_ops_actions() {
    let mut app = test_app();
    let mut driver = TuiTestDriver::new(120, 48);

    driver.key(
        &mut app,
        modified_key(KeyCode::Char('h'), KeyModifiers::CONTROL),
    );

    driver.assert_visible(&app, action(ActionId::RefreshAgents).label);
    driver.assert_visible(&app, "Workspaces");
    driver.assert_visible(&app, action(ActionId::ShowHelp).label);
    driver.key(&mut app, key(KeyCode::End));
    driver.assert_visible(&app, "Columns and collection actions");
}

#[test]
fn agent_help_is_reachable_and_contextual() {
    let mut app = test_app();
    let mut driver = TuiTestDriver::new(120, 48);

    driver.key(
        &mut app,
        modified_key(KeyCode::Char('h'), KeyModifiers::CONTROL),
    );

    assert_eq!(app.mode, InteractionMode::Help);
    driver.assert_visible(&app, "Agents Overview");
    driver.key(&mut app, key(KeyCode::End));
    driver.assert_visible(&app, "left / right");
    driver.assert_visible(&app, "Include or exclude focused agent");
}

#[test]
fn legacy_repl_key_does_not_change_help_context() {
    let mut app = test_app();
    let mut driver = TuiTestDriver::new(120, 48);

    driver.key(&mut app, key(KeyCode::Char('r')));
    assert_eq!(app.mode, InteractionMode::AgentFilter);
    assert_eq!(app.ops.agents.query, "r");
    driver.key(&mut app, key(KeyCode::Esc));
    driver.key(
        &mut app,
        modified_key(KeyCode::Char('h'), KeyModifiers::CONTROL),
    );

    assert_eq!(app.mode, InteractionMode::Help);
    driver.assert_visible(&app, "Agents Overview");
}

#[test]
fn legacy_build_key_does_not_change_help_context() {
    let mut app = test_app();
    let mut driver = TuiTestDriver::new(120, 48);

    driver.key(&mut app, key(KeyCode::Char('b')));
    assert_eq!(app.mode, InteractionMode::AgentFilter);
    assert_eq!(app.ops.agents.query, "b");
    driver.key(&mut app, key(KeyCode::Esc));
    driver.key(
        &mut app,
        modified_key(KeyCode::Char('h'), KeyModifiers::CONTROL),
    );

    assert_eq!(app.mode, InteractionMode::Help);
    driver.assert_visible(&app, "Agents Overview");
}

#[test]
fn unavailable_palette_action_renders_reason_and_does_not_execute() {
    let mut app = test_app();

    app.handle_key(modified_key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    for character in "refresh agents".chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }
    let frame = render_app_text(&app);

    assert!(frame.contains("Refresh Agents"), "{frame}");
    let frame = render_app_text_at(&app, 160, 30);
    assert!(frame.contains("context executor unavailable"), "{frame}");

    app.handle_key(key(KeyCode::Enter));

    assert_eq!(app.mode, InteractionMode::Palette);
    assert!(!app.ops.agents.refresh_running);
    assert!(app.ops.agents.last_error.is_none());
}

#[test]
fn closes_help_with_escape() {
    let mut app = test_app();

    app.handle_key(modified_key(KeyCode::Char('h'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Esc));
    let frame = render_app_text(&app);

    assert!(!frame.contains("Keyboard Shortcuts"), "{frame}");
    assert!(frame.contains("[ Ops ]"), "{frame}");
}

#[test]
fn opens_help_from_palette_action() {
    let mut app = test_app();

    app.handle_key(modified_key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    for character in "help".chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }
    app.handle_key(key(KeyCode::Enter));
    let frame = render_app_text(&app);

    assert!(frame.contains("Keyboard Shortcuts"), "{frame}");
    assert!(!frame.contains("[ Commands ]"), "{frame}");
}

#[test]
fn legacy_command_option_shortcuts_are_not_exposed() {
    let mut app = test_app();

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('y')));
    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('r')));

    assert!(!app.command_options.yes);
    assert!(!app.command_options.reset);
}

#[test]
fn production_footer_omits_legacy_command_flags() {
    let app = test_app();

    let frame = render_app_text(&app);
    assert!(!frame.contains("yes:"), "{frame}");
    assert!(!frame.contains("reset:"), "{frame}");
}

#[test]
fn bare_build_key_starts_agent_find_in_ops_first_shell() {
    let mut app = test_app();

    app.handle_key(key(KeyCode::Char('b')));

    assert!(app.command_run.is_none());
    assert_eq!(app.active_workspace, Workspace::Ops);
    assert_eq!(app.mode, InteractionMode::AgentFilter);
    assert_eq!(app.ops.agents.query, "b");
}

#[test]
fn bare_clean_key_starts_agent_find_in_ops_first_shell() {
    let mut app = test_app();

    app.handle_key(key(KeyCode::Char('c')));

    assert!(app.command_run.is_none());
    assert_eq!(app.active_workspace, Workspace::Ops);
    assert_eq!(app.mode, InteractionMode::AgentFilter);
    assert_eq!(app.ops.agents.query, "c");
}

#[test]
fn clean_palette_action_opens_a_review_form() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;

    app.handle_key(modified_key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    for character in "clean".chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }
    app.handle_key(key(KeyCode::Enter));

    assert!(app.command_run.is_none());
    assert_eq!(app.mode, InteractionMode::CommandForm);
    assert!(matches!(
        app.command_form,
        Some(CommandReviewForm {
            kind: CommandKind::Clean,
            ..
        })
    ));
}

#[test]
fn review_forms_start_on_run_and_hide_internal_build_steps() {
    let mut app = test_app();
    app.open_command_form(CommandKind::Build);

    let frame = render_app_text_at(&app, 120, 32);

    assert_eq!(app.command_form.as_ref().map(|form| form.selected), Some(0));
    assert!(frame.contains("[ Run ]"), "{frame}");
    assert!(!frame.contains("step check"), "{frame}");
    assert!(frame.contains("skip check"), "{frame}");
}

#[test]
fn review_form_field_order_keeps_confirmation_options_first() {
    let build = CommandReviewForm::new(CommandKind::Build, CommandFormValues::default());
    assert_eq!(
        command_form_rows(&build)
            .iter()
            .map(|row| row.label)
            .collect::<Vec<_>>(),
        vec!["--yes", "skip check", "force build"]
    );

    let server = SessionReviewForm::Server {
        values: ServerFormValues::new("unused"),
        selected: 0,
        editing: None,
        restart: false,
        error: None,
    };
    assert_eq!(
        session_form_rows(&server)
            .iter()
            .map(|row| row.label)
            .take(2)
            .collect::<Vec<_>>(),
        vec!["clean", "--yes"]
    );
}

#[test]
fn free_text_review_edits_are_transactional() {
    let mut app = test_app();
    app.open_command_form(CommandKind::Deploy);
    let form = app.command_form.as_mut().expect("deploy review form");
    form.selected = 4;
    form.values.rollback_version = "7".to_string();
    form.values.rollback_revision = "keep-until-apply".to_string();

    app.handle_command_form_key(key(KeyCode::Enter), None);
    app.handle_command_form_key(
        modified_key(KeyCode::Char('u'), KeyModifiers::CONTROL),
        None,
    );
    app.handle_command_form_key(key(KeyCode::Char('9')), None);
    app.handle_command_form_key(key(KeyCode::Esc), None);

    let form = app.command_form.as_ref().expect("deploy review form");
    assert_eq!(form.values.rollback_version, "7");
    assert_eq!(form.values.rollback_revision, "keep-until-apply");

    app.handle_command_form_key(key(KeyCode::Enter), None);
    app.handle_command_form_key(
        modified_key(KeyCode::Char('u'), KeyModifiers::CONTROL),
        None,
    );
    app.handle_command_form_key(key(KeyCode::Char('9')), None);
    app.handle_command_form_key(key(KeyCode::Enter), None);

    let form = app.command_form.as_ref().expect("deploy review form");
    assert_eq!(form.values.rollback_version, "9");
    assert!(form.values.rollback_revision.is_empty());
}

#[test]
fn free_text_editor_moves_across_unicode_boundaries_and_scrolls_to_cursor() {
    let mut editor = TextEditState::new("abé界");
    editor.move_left();
    editor.backspace();
    editor.insert('🙂');

    assert_eq!(editor.draft, "ab🙂界");
    assert!(editor.draft.is_char_boundary(editor.cursor));
    let (visible, cursor_column) = editor.viewport(4);
    assert!(UnicodeWidthStr::width(visible.as_str()) <= 4);
    assert!(cursor_column < 4);
}

#[test]
fn active_free_text_review_field_shows_cursor_and_input_background() {
    let mut app = test_app();
    app.open_command_form(CommandKind::Deploy);
    app.command_form
        .as_mut()
        .expect("deploy review form")
        .selected = 4;
    app.handle_command_form_key(key(KeyCode::Enter), None);

    let (_, cursor) = render_app_text_and_cursor(&app);
    let buffer = render_app_buffer_at(&app, 100, 24);
    assert_ne!((cursor.x, cursor.y), (0, 0));
    assert_eq!(buffer[(cursor.x, cursor.y)].bg, theme().input_background);
    let frame = render_buffer_text(&buffer);
    assert!(frame.contains("enter Apply"), "{frame}");
    assert!(frame.contains("esc Cancel edit"), "{frame}");
}

#[test]
fn review_and_quit_dialogs_render_at_supported_extremes() {
    for (width, height) in [(120, 32), (64, 16), (40, 8), (1, 1)] {
        let mut command = test_app();
        command.open_command_form(CommandKind::Build);
        render_app_text_at(&command, width, height);

        let mut session = test_app();
        session.open_repl_form(false);
        render_app_text_at(&session, width, height);

        let mut quit = test_app();
        quit.command_run = Some(CommandRun::new(
            1,
            CommandKind::Build,
            vec!["build".to_string()],
            CommandOptions::default(),
            "sample-app:local".to_string(),
        ));
        quit.request_quit();
        render_app_text_at(&quit, width, height);
    }
}

#[test]
fn rendered_layout_drives_exact_nested_terminal_size() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;
    app.dev_primary = DevView::BuildDeploy;
    app.dev_focus = DevView::BuildDeploy;
    app.start_command(CommandKind::Build, None);

    render_app_text_at(&app, 120, 32);
    app.sync_nested_session_sizes();

    let area = snapshot_region(&app, RegionKind::DevViewBody(DevView::BuildDeploy));
    let (cols, rows) = pty_size_for_region(area);
    assert_eq!(
        app.command_run.as_ref().map(|run| run.terminal.size()),
        Some((rows, cols))
    );
}

#[test]
fn production_shell_omits_legacy_command_status() {
    let mut app = test_app();

    app.command_run = Some(CommandRun::new(
        1,
        CommandKind::Build,
        vec!["build".to_string()],
        CommandOptions::default(),
        "sample-app:local".to_string(),
    ));
    let frame = render_app_text(&app);

    assert!(!frame.contains("golem build"), "{frame}");
}

#[test]
fn output_input_row_is_hidden_when_idle() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;

    let frame = render_app_text(&app);
    assert!(!frame.contains("stdin"), "{frame}");
}

#[test]
fn production_shell_omits_legacy_command_input_row() {
    let mut app = test_app();

    app.handle_key(key(KeyCode::Char('b')));
    let frame = render_app_text(&app);
    assert!(!frame.contains("stdin"), "{frame}");

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('y')));
    let frame = render_app_text(&app);
    assert!(!frame.contains("stdin"), "{frame}");
}

#[test]
fn output_input_row_is_hidden_for_yes_command() {
    let mut app = test_app();

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('y')));
    app.handle_key(key(KeyCode::Char('b')));
    let frame = render_app_text(&app);

    assert!(!frame.contains("stdin"), "{frame}");
}

#[test]
fn bare_build_key_opens_agent_find_with_a_cursor() {
    let mut app = test_app();

    app.handle_key(key(KeyCode::Char('b')));
    let (_, cursor) = render_app_text_and_cursor(&app);

    assert_eq!(app.mode, InteractionMode::AgentFilter);
    assert_eq!(app.ops.agents.query, "b");
    assert_ne!((cursor.x, cursor.y), (0, 0));
}

#[test]
fn nested_terminal_autofollows_and_scrolls() {
    let mut output = TerminalScreen::new(3, 40);

    for index in 0..20 {
        output.feed(format!("line {index}\r\n").as_bytes());
    }
    assert_eq!(output.scrollback(), 0);
    assert!(output.plain_text().contains("line 19"));

    output.scroll_up(5);
    assert_eq!(output.scrollback(), 5);

    output.scroll_bottom();
    assert_eq!(output.scrollback(), 0);
}

#[test]
fn nested_terminal_top_scroll_fills_viewport() {
    let mut output = TerminalScreen::new(5, 40);

    for index in 0..20 {
        output.feed(format!("line {index}\r\n").as_bytes());
    }
    output.scroll_top();

    let lines = output.lines();
    let text = lines.iter().map(ToString::to_string).collect::<String>();
    assert_eq!(lines.len(), 5);
    assert!(text.contains("line 0"), "{text}");
    assert!(text.contains("line 4"), "{text}");
}

#[test]
fn output_scrollbar_position_reaches_top_and_bottom() {
    assert_eq!(output_scrollbar_position(20, 5, 15), 0);
    assert_eq!(output_scrollbar_position(20, 5, 0), 19);
}

#[test]
fn output_scroll_helpers_remain_available_for_future_dev_views() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;
    app.dev_focus = DevView::BuildDeploy;
    app.command_run = Some(CommandRun::new(
        1,
        CommandKind::Build,
        vec!["build".to_string()],
        CommandOptions::default(),
        "sample-app:local".to_string(),
    ));
    app.set_command_status(CommandStatus::Succeeded);
    for index in 0..40 {
        app.append_command_output(format!("line {index}\r\n").as_bytes());
    }

    app.scroll_output_up_by(10);
    assert_eq!(
        app.command_run
            .as_ref()
            .map(|run| run.terminal.scrollback()),
        Some(10)
    );

    app.scroll_output_up_by(3);
    assert_eq!(
        app.command_run
            .as_ref()
            .map(|run| run.terminal.scrollback()),
        Some(13)
    );

    app.scroll_output_down_by(3);
    assert_eq!(
        app.command_run
            .as_ref()
            .map(|run| run.terminal.scrollback()),
        Some(10)
    );
}

#[test]
fn tui_control_page_up_enters_scrollback_and_escape_returns_to_tui() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;
    app.dev_primary = DevView::BuildDeploy;
    app.dev_focus = DevView::BuildDeploy;
    app.command_run = Some(CommandRun::new(
        1,
        CommandKind::Build,
        vec!["build".to_string()],
        CommandOptions::default(),
        "sample-app:local".to_string(),
    ));
    for index in 0..30 {
        app.append_command_output(format!("line {index}\r\n").as_bytes());
    }
    app.mode.replace(InteractionMode::TerminalInput);

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert_eq!(app.mode, InteractionMode::Normal);
    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(app.mode, InteractionMode::TerminalScrollback);
    assert!(app.command_run.as_ref().unwrap().terminal.scrollback() > 0);

    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.mode, InteractionMode::Normal);
    assert_eq!(app.command_run.as_ref().unwrap().terminal.scrollback(), 0);
}

#[test]
fn nested_cli_summary_does_not_repeat_input_handoff_shortcuts() {
    let mut app = test_app();
    app.open_dev_workspace(DevView::Repl);
    app.start_repl_with_values(ReplFormValues::default(), None);

    let frame = render_app_text_at(&app, 140, 30);

    assert!(frame.contains("input CLI · session repl"), "{frame}");
    assert!(!frame.contains("input CLI · ctrl+x"), "{frame}");
    assert!(!frame.contains("action ctrl+x"), "{frame}");
    assert!(frame.contains("ctrl+x TUI control"), "{frame}");
}

#[test]
fn command_stop_action_cancels_then_force_kills_running_command() {
    let mut app = test_app();

    app.start_command(CommandKind::Build, None);
    app.cancel_or_force_kill_command();
    app.command_run.as_mut().unwrap().stop_requested_at = Some(Instant::now() - FORCE_STOP_DELAY);
    assert_eq!(
        app.command_run.as_ref().map(|run| run.status),
        Some(CommandStatus::Cancelling)
    );

    app.cancel_or_force_kill_command();
    assert_eq!(
        app.command_run.as_ref().map(|run| run.status),
        Some(CommandStatus::Killed)
    );
    assert_eq!(app.mode, InteractionMode::Normal);
}

#[test]
fn spinner_tick_advances_running_command() {
    let mut app = test_app();
    let (tx, _rx) = test_event_channel();

    app.start_command(CommandKind::Build, None);
    assert_eq!(
        app.command_run.as_ref().map(|run| run.spinner_frame),
        Some(0)
    );

    app.handle_event(TuiEvent::SpinnerTick(1), &tx);
    assert_eq!(
        app.command_run.as_ref().map(|run| run.spinner_frame),
        Some(1)
    );
    assert_eq!(app.active_workspace, Workspace::Dev);
    assert_eq!(app.dev_focus, DevView::BuildDeploy);
}

#[test]
fn agent_refresh_spinner_is_generation_scoped_and_visible() {
    let mut app = test_app();
    let (tx, _rx) = test_event_channel();
    app.ops.agents.refresh_running = true;
    app.ops.agents.refresh_generation = 7;

    app.handle_event(
        TuiEvent::Ops(OpsEvent::AgentRefreshSpinnerTick { generation: 6 }),
        &tx,
    );
    assert_eq!(app.ops.agents.refresh_spinner_frame, 0);
    app.handle_event(
        TuiEvent::Ops(OpsEvent::AgentRefreshSpinnerTick { generation: 7 }),
        &tx,
    );
    assert_eq!(app.ops.agents.refresh_spinner_frame, 1);

    let frame = render_app_text_at(&app, 120, 30);
    assert!(frame.contains("[\\ refreshing]"), "{frame}");
    assert!(frame.contains("[\\ Loading] Refreshing agents"), "{frame}");
}

#[test]
fn full_tick_channel_is_not_treated_as_closed() {
    let (tx, _rx) = mpsc::channel(1);
    tx.try_send(TuiEvent::SpinnerTick(1)).expect("first tick");

    assert!(!event_channel_closed(tx.try_send(TuiEvent::SpinnerTick(2))));
}

#[test]
async fn terminal_and_control_events_preempt_buffered_nested_cli_output() {
    let (terminal_tx, mut terminal_rx) = mpsc::channel(4);
    let (control_tx, mut control_rx) = mpsc::channel(4);
    let (output_tx, mut output_rx) = mpsc::channel(4);
    output_tx
        .send(TuiEvent::NestedCli {
            target: NestedCliTarget::Server,
            event: NestedCliEvent::Output(b"bulk server output".to_vec()),
        })
        .await
        .unwrap();
    control_tx.send(TuiEvent::SpinnerTick(7)).await.unwrap();
    terminal_tx.send(Event::Resize(101, 37)).await.unwrap();

    assert!(matches!(
        next_tui_event(&mut terminal_rx, &mut control_rx, &mut output_rx).await,
        Some(TuiEvent::Terminal(Event::Resize(101, 37)))
    ));
    assert!(matches!(
        next_tui_event(&mut terminal_rx, &mut control_rx, &mut output_rx).await,
        Some(TuiEvent::SpinnerTick(7))
    ));
    assert!(matches!(
        next_tui_event(&mut terminal_rx, &mut control_rx, &mut output_rx).await,
        Some(TuiEvent::NestedCli {
            target: NestedCliTarget::Server,
            event: NestedCliEvent::Output(_),
        })
    ));
}

#[test]
fn tight_agent_tables_reserve_more_width_for_agent_id() {
    let state = PaneTableState::new(&AGENT_COLUMNS, 0);
    let rows: &[&[&str]] = &[&[
        "agent-with-a-long-structured-identifier",
        "CartAgent(\"alice\")",
        "Running",
        "LongAgentType",
        "long-component-name",
        "123",
        "42",
        "2026-10-07T12:00:00Z",
    ]];

    let resolved = responsive_table_columns(&AGENT_COLUMNS, rows, &state, 48);

    assert_eq!(resolved[0].width, 18);
    assert!(resolved[0].width > resolved[1].width);
    assert!(resolved[0].width > resolved[2].width);
    assert!(resolved[0].width > resolved[3].width);
}

#[test]
fn dev_server_is_a_normal_view_not_a_global_drawer() {
    let mut app = test_app();

    app.open_dev_workspace(DevView::Server);
    let frame = render_app_text(&app);

    assert_eq!(app.active_workspace, Workspace::Dev);
    assert!(frame.contains("( Ops )"), "{frame}");
    assert!(frame.contains("Server"), "{frame}");
    assert_eq!(
        frame
            .matches("○ stopped · input TUI · session server")
            .count(),
        1,
        "{frame}"
    );
}

#[test]
fn server_form_clean_is_applied_to_the_reviewed_command() {
    let app = test_app();
    let mut values = ServerFormValues::new(&app.selected_target.context.config_dir);
    values.clean = true;
    let args = server_args_from_values(&values);

    assert_eq!(args, vec!["server", "run", "--clean"]);
}

#[test]
fn server_ports_file_is_optional_and_only_emitted_when_configured() {
    let app = test_app();
    let mut values = ServerFormValues::new(&app.selected_target.context.config_dir);
    assert_eq!(server_args_from_values(&values), vec!["server", "run"]);

    values.ports_file = " ./ports.json ".to_string();
    assert_eq!(
        server_args_from_values(&values),
        vec!["server", "run", "--ports-file", "./ports.json"]
    );
}

#[test]
fn server_launch_reveals_its_view_but_stays_tui_owned() {
    let mut app = test_app();
    app.start_server_with_values(ServerFormValues::new("unused"), None);

    assert_eq!(app.active_workspace, Workspace::Dev);
    assert_eq!(app.dev_focus, DevView::Server);
    assert!(app.dev_view_visible(DevView::Server));
    assert_eq!(app.mode, InteractionMode::Normal);
    assert_eq!(app.server.run.status, ServerStatus::Starting);

    app.server.run.mark_spawned();
    assert_eq!(app.server.run.status, ServerStatus::Running);
    let frame = render_app_text_at(&app, 120, 30);
    assert!(frame.contains("Server ● running"), "{frame}");
    assert!(frame.contains("enter CLI input"), "{frame}");
    assert!(frame.contains("TUI · enter → CLI"), "{frame}");
}

#[test]
fn reviewed_dev_commands_build_exact_nested_cli_arguments() {
    let app = test_app();
    let build = CommandFormValues {
        skip_check: true,
        force_build: true,
        yes: true,
        ..CommandFormValues::default()
    };
    assert_eq!(
        app.command_args(CommandKind::Build, &build),
        vec!["build", "--skip-check", "--force-build", "--yes",]
    );

    let plan = CommandFormValues {
        force_build: true,
        full_diff: true,
        rollback_version: " 7 ".to_string(),
        rollback_revision: "ignored".to_string(),
        post_deploy: PostDeployPolicy::Reset,
        yes: true,
        ..CommandFormValues::default()
    };
    assert_eq!(
        app.command_args(CommandKind::Plan, &plan),
        vec![
            "deploy",
            "--plan",
            "--force-build",
            "--full-diff",
            "--version",
            "7",
            "--reset",
            "--yes",
        ]
    );

    let deploy = CommandFormValues {
        rollback_revision: " 11 ".to_string(),
        post_deploy: PostDeployPolicy::UpdateManual,
        ..CommandFormValues::default()
    };
    assert_eq!(
        app.command_args(CommandKind::Deploy, &deploy),
        vec!["deploy", "--revision", "11", "--update-agents", "manual",]
    );
    assert_eq!(
        app.command_args(
            CommandKind::Clean,
            &CommandFormValues {
                yes: true,
                ..CommandFormValues::default()
            }
        ),
        vec!["clean", "--yes"]
    );
}

#[test]
fn reviewed_server_and_repl_build_exact_nested_cli_arguments() {
    let server = ServerFormValues {
        system_memory_override: " 2GiB ".to_string(),
        router_address: " 127.0.0.2 ".to_string(),
        router_port: "9010".to_string(),
        custom_request_port: "9011".to_string(),
        mcp_port: "9012".to_string(),
        ports_file: " ./ports.json ".to_string(),
        data_dir: " ./data ".to_string(),
        agent_filesystem_root: " ./agents ".to_string(),
        clean: true,
        yes: true,
    };
    assert_eq!(
        server_args_from_values(&server),
        vec![
            "server",
            "run",
            "--system-memory-override",
            "2GiB",
            "--router-addr",
            "127.0.0.2",
            "--router-port",
            "9010",
            "--custom-request-port",
            "9011",
            "--mcp-port",
            "9012",
            "--ports-file",
            "./ports.json",
            "--data-dir",
            "./data",
            "--agent-filesystem-root",
            "./agents",
            "--clean",
            "--yes",
        ]
    );

    let repl = ReplFormValues {
        language: " javascript ".to_string(),
        stream_logs: false,
        auto_imports: false,
        post_deploy: PostDeployPolicy::Redeploy,
        yes: true,
    };
    assert_eq!(
        repl_args_from_values(&repl),
        vec![
            "repl",
            "--language",
            "javascript",
            "--disable-stream",
            "--disable-auto-imports",
            "--redeploy-agents",
            "--yes",
        ]
    );
}

#[test]
fn reviewed_form_memory_is_context_scoped_and_yes_is_one_shot() {
    let mut app = test_app();
    app.command_form = Some(CommandReviewForm::new(
        CommandKind::Deploy,
        CommandFormValues {
            full_diff: true,
            post_deploy: PostDeployPolicy::Reset,
            yes: true,
            ..CommandFormValues::default()
        },
    ));
    if let Some(form) = app.command_form.as_mut() {
        form.values.yes = true;
    }
    app.launch_command_form(None);
    app.open_command_form(CommandKind::Deploy);
    let remembered = &app.command_form.as_ref().expect("command form").values;
    assert!(remembered.full_diff);
    assert_eq!(remembered.post_deploy, PostDeployPolicy::Reset);
    assert!(!remembered.yes);

    app.selected_target.context.environment = "other".to_string();
    app.open_command_form(CommandKind::Deploy);
    let other_context = &app
        .command_form
        .as_ref()
        .expect("other context form")
        .values;
    assert!(!other_context.full_diff);
    assert_eq!(other_context.post_deploy, PostDeployPolicy::None);
    assert!(!other_context.yes);
}

#[test]
fn reviewed_session_forms_remember_values_but_not_yes() {
    let mut server_app = test_app();
    let mut server_values = ServerFormValues::new(&server_app.selected_target.context.config_dir);
    server_values.data_dir = "./data".to_string();
    server_values.clean = true;
    server_values.yes = true;
    server_app.session_form = Some(SessionReviewForm::Server {
        values: server_values,
        selected: 10,
        editing: None,
        restart: false,
        error: None,
    });
    server_app.launch_session_form(None);
    server_app.open_server_form(false, false);
    let SessionReviewForm::Server { values, .. } = server_app
        .session_form
        .as_ref()
        .expect("remembered server form")
    else {
        panic!("expected server form");
    };
    assert_eq!(values.data_dir, "./data");
    assert!(values.clean);
    assert!(!values.yes);

    let mut repl_app = test_app();
    repl_app.session_form = Some(SessionReviewForm::Repl {
        values: ReplFormValues {
            language: "javascript".to_string(),
            stream_logs: false,
            auto_imports: false,
            post_deploy: PostDeployPolicy::Reset,
            yes: true,
        },
        selected: 5,
        editing: None,
        restart: false,
    });
    repl_app.launch_session_form(None);
    repl_app.open_repl_form(false);
    let SessionReviewForm::Repl { values, .. } = repl_app
        .session_form
        .as_ref()
        .expect("remembered repl form")
    else {
        panic!("expected repl form");
    };
    assert_eq!(values.language, "javascript");
    assert!(!values.stream_logs);
    assert!(!values.auto_imports);
    assert_eq!(values.post_deploy, PostDeployPolicy::Reset);
    assert!(!values.yes);
}

#[test]
fn server_start_and_restart_always_open_review_forms() {
    let mut app = test_app();
    app.open_server_form(false, false);
    assert_eq!(app.server.run.status, ServerStatus::Stopped);
    assert_eq!(app.mode, InteractionMode::SessionForm);
    assert!(matches!(
        app.session_form,
        Some(SessionReviewForm::Server { restart: false, .. })
    ));

    app.server.run.status = ServerStatus::Running;
    app.open_server_form(true, true);
    assert_eq!(app.server.run.status, ServerStatus::Running);
    assert!(matches!(
        app.session_form,
        Some(SessionReviewForm::Server {
            restart: true,
            values: ServerFormValues { clean: true, .. },
            ..
        })
    ));
}

#[test]
fn server_shortcut_is_not_exposed_in_ops_first_shell() {
    let mut app = test_app();

    app.handle_key(key(KeyCode::Char('s')));
    assert_eq!(app.active_workspace, Workspace::Ops);
    assert_eq!(app.server.run.status, ServerStatus::Stopped);

    app.server.run.status = ServerStatus::Running;
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.server.run.status, ServerStatus::Running);
}

#[test]
fn server_start_action_opens_review_without_rearranging_views() {
    let mut app = test_app();
    let workspace = app.active_workspace;
    let focus = app.dev_focus;
    let visible = app.layout.dev_visible;

    app.execute_action(ActionId::StartServer, None);

    assert_eq!(app.active_workspace, workspace);
    assert_eq!(app.dev_focus, focus);
    assert_eq!(app.layout.dev_visible, visible);
    assert_eq!(app.server.run.status, ServerStatus::Stopped);
    assert_eq!(app.mode, InteractionMode::SessionForm);
}

#[test]
fn lifecycle_palette_exposes_only_state_valid_verbs() {
    let mut app = test_app();
    app.active_workspace = Workspace::Dev;
    let ids = |app: &TuiApp| {
        palette_actions(PaletteScope::All, app)
            .into_iter()
            .map(|action| action.id)
            .collect::<HashSet<_>>()
    };

    let stopped = ids(&app);
    assert!(stopped.contains(&ActionId::StartServer));
    assert!(stopped.contains(&ActionId::StartRepl));
    assert!(!stopped.contains(&ActionId::StopServer));
    assert!(!stopped.contains(&ActionId::RestartServer));

    app.server.run.status = ServerStatus::Running;
    app.repl.run.status = ReplStatus::Running;
    let running = ids(&app);
    assert!(running.contains(&ActionId::StopServer));
    assert!(running.contains(&ActionId::RestartServer));
    assert!(running.contains(&ActionId::StopRepl));
    assert!(running.contains(&ActionId::RestartRepl));
    assert!(!running.contains(&ActionId::StartServer));
    assert!(!running.contains(&ActionId::StartRepl));

    app.server.run.status = ServerStatus::Stopping;
    app.server.run.stop_requested_at = Some(Instant::now());
    app.repl.run.status = ReplStatus::Stopping;
    app.repl.run.stop_requested_at = Some(Instant::now() - FORCE_STOP_DELAY);
    let stopping = ids(&app);
    assert!(stopping.contains(&ActionId::ForceStopServer));
    assert!(stopping.contains(&ActionId::ForceStopRepl));
    assert_eq!(
        app.action_availability(action(ActionId::ForceStopServer)),
        ActionAvailability::Unavailable("available five seconds after stop is requested")
    );
    assert_eq!(
        app.action_availability(action(ActionId::ForceStopRepl)),
        ActionAvailability::Available
    );
}

#[test]
fn dev_execution_reveals_and_focuses_its_owning_view() {
    let mut command = test_app();
    command.dev_primary = DevView::Repl;
    command.dev_focus = DevView::Repl;
    command.layout.dev_visible = [false, false, true];
    let command_primary = command.dev_primary;
    command.start_command(CommandKind::Build, None);
    assert_eq!(command.active_workspace, Workspace::Dev);
    assert_eq!(command.dev_primary, command_primary);
    assert_eq!(command.dev_focus, DevView::BuildDeploy);
    assert!(command.dev_view_visible(DevView::BuildDeploy));
    assert_eq!(command.mode, InteractionMode::TerminalInput);

    let mut server = test_app();
    server.dev_primary = DevView::BuildDeploy;
    server.dev_focus = DevView::BuildDeploy;
    server.layout.dev_visible = [true, false, false];
    server.start_server_with_values(ServerFormValues::new("unused"), None);
    assert_eq!(server.active_workspace, Workspace::Dev);
    assert_eq!(server.dev_primary, DevView::BuildDeploy);
    assert_eq!(server.dev_focus, DevView::Server);
    assert!(server.dev_view_visible(DevView::Server));
    assert_eq!(server.mode, InteractionMode::Normal);

    let mut repl = test_app();
    repl.dev_primary = DevView::BuildDeploy;
    repl.dev_focus = DevView::BuildDeploy;
    repl.layout.dev_visible = [true, false, false];
    repl.start_repl_with_values(ReplFormValues::default(), None);
    assert_eq!(repl.active_workspace, Workspace::Dev);
    assert_eq!(repl.dev_primary, DevView::BuildDeploy);
    assert_eq!(repl.dev_focus, DevView::Repl);
    assert!(repl.dev_view_visible(DevView::Repl));
    assert_eq!(repl.mode, InteractionMode::TerminalInput);
}

#[test]
fn visible_nested_cli_launches_take_input_without_promoting() {
    let mut command = test_app();
    command.active_workspace = Workspace::Dev;
    command.dev_primary = DevView::BuildDeploy;
    command.dev_focus = DevView::BuildDeploy;
    command.layout.dev_visible = [true, false, false];
    command.start_command(CommandKind::Build, None);
    assert_eq!(command.mode, InteractionMode::TerminalInput);

    let mut repl = test_app();
    repl.open_dev_workspace(DevView::Repl);
    let primary = repl.dev_primary;
    let visible = repl.layout.dev_visible;
    repl.start_repl_with_values(ReplFormValues::default(), None);
    assert_eq!(repl.dev_primary, primary);
    assert_eq!(repl.layout.dev_visible, visible);
    assert_eq!(repl.mode, InteractionMode::TerminalInput);
}

#[test]
fn server_logs_are_separate_from_command_output_buffers() {
    let mut app = test_app();

    app.start_command(CommandKind::Build, None);
    app.append_command_output(b"command log\n");
    app.server.run.terminal.feed(b"server log\n");

    let command = app.command_run.as_ref().unwrap().terminal.plain_text();
    let server = app.server.run.terminal.plain_text();
    assert!(command.contains("command log"));
    assert!(!command.contains("server log"));
    assert!(server.contains("server log"));
    assert!(!server.contains("command log"));
}

#[test]
fn server_mouse_scrolls_logs() {
    let mut app = test_app();
    app.open_dev_workspace(DevView::Server);
    for index in 0..40 {
        app.server
            .run
            .terminal
            .feed(format!("server line {index}\r\n").as_bytes());
    }
    render_app_text(&app);
    let server = snapshot_region(&app, RegionKind::DevViewBody(DevView::Server));

    app.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: server.x.saturating_add(1),
            row: server.y.saturating_add(2),
            modifiers: KeyModifiers::empty(),
        },
        None,
    );

    assert_eq!(app.server.run.terminal.scrollback(), 3);
    assert_eq!(app.mode, InteractionMode::TerminalScrollback);
}

#[test]
fn production_layout_omits_legacy_dev_panel_regions() {
    let app = test_app();
    render_app_text_at(&app, 120, 32);
    assert!(
        app.geometry
            .region(RegionKind::DevViewBody(DevView::BuildDeploy))
            .is_none()
    );
}

#[test]
fn production_layout_exposes_both_workspace_selectors() {
    let app = test_app();
    render_app_text_at(&app, 120, 32);
    let snapshot = app.geometry.snapshot().unwrap();
    assert!(
        snapshot
            .region(RegionKind::Workspace(Workspace::Ops))
            .is_some()
    );
    assert!(
        snapshot
            .region(RegionKind::Workspace(Workspace::Dev))
            .is_some()
    );
}

#[test]
fn production_layout_does_not_expose_dev_panel_hit_targets() {
    let app = test_app();
    render_app_text_at(&app, 120, 32);
    assert!(
        app.geometry
            .region(RegionKind::DevViewBody(DevView::BuildDeploy))
            .is_none()
    );
}

#[test]
fn mouse_click_agent_row_selects_agent() {
    let mut app = test_app();
    app.active_workspace = Workspace::Ops;
    app.ops.agents.agents = sample_agents();
    render_app_text_at(&app, 120, 32);
    let list = snapshot_region(&app, RegionKind::OpsList);

    app.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), list.x + 4, list.y),
        None,
    );
    assert_eq!(app.ops.agents.selected, 0);

    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            list.x + 4,
            list.y + 3,
        ),
        None,
    );

    assert_eq!(app.ops.agents.selected, 1);
}

#[test]
fn mouse_click_keeps_the_visible_agent_viewport_anchored() {
    let mut app = test_app();
    let template = sample_agents()[0].clone();
    app.ops.agents.agents = (0..40)
        .map(|index| {
            let mut agent = template.clone();
            agent.agent_id = format!("cart-{index:02}");
            agent
        })
        .collect();
    render_app_text_at(&app, 120, 16);
    app.scroll_agent_list(14, false);
    render_app_text_at(&app, 120, 16);
    let first = app.ops.agents.table_first_visible_row.get();
    assert!(first > 0);
    let list = snapshot_region(&app, RegionKind::OpsList);

    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            list.x + 4,
            list.y + 3,
        ),
        None,
    );
    render_app_text_at(&app, 120, 16);

    assert_eq!(app.ops.agents.selected, first + 1);
    assert_eq!(app.ops.agents.table_first_visible_row.get(), first);
}

#[test]
fn mouse_wheel_moves_the_agent_list_selection() {
    let mut app = test_app();
    app.active_workspace = Workspace::Ops;
    app.ops.agents.agents = sample_agents();
    render_app_text_at(&app, 120, 32);
    let list = snapshot_region(&app, RegionKind::OpsList);

    app.handle_mouse(
        mouse(MouseEventKind::ScrollDown, list.x + 4, list.y + 4),
        None,
    );
    assert_eq!(app.ops.agents.selected, 2);
    assert_eq!(app.ops.agents.focus, AgentOverviewFocus::List);

    app.handle_mouse(
        mouse(MouseEventKind::ScrollUp, list.x + 4, list.y + 4),
        None,
    );
    assert_eq!(app.ops.agents.selected, 0);
}

#[test]
fn continuation_is_requested_explicitly_not_by_navigation() {
    let mut app = test_app();
    let (tx, _rx) = test_event_channel();
    app.active_workspace = Workspace::Ops;
    app.ops.agents.agents = sample_agents();
    let mut cursor = crate::model::agent::AgentListCursor::default();
    cursor.insert(
        golem_common::model::component::ComponentId(uuid::Uuid::nil()),
        &golem_common::model::agent::AgentTypeName("CartAgent".to_string()),
        golem_common::model::ScanCursor::new("next".to_string()),
    );
    app.ops.agents.paging.finish_request(false, Some(cursor));
    render_app_text_at(&app, 120, 32);
    let list = snapshot_region(&app, RegionKind::OpsList);

    app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            list.x + 4,
            list.y + 4,
        ),
        Some(&tx),
    );

    assert_eq!(app.ops.agents.selected, 2);
    assert!(app.ops.agents.last_error.is_none());

    app.handle_key_with_events(key(KeyCode::End), Some(&tx));
    assert!(app.ops.agents.last_error.is_none());
    app.handle_mouse(
        mouse(MouseEventKind::ScrollDown, list.x + 4, list.y + 4),
        Some(&tx),
    );
    assert!(app.ops.agents.last_error.is_none());

    app.handle_key_with_events(
        modified_key(KeyCode::Char('l'), KeyModifiers::CONTROL),
        Some(&tx),
    );
    assert_eq!(
        app.ops.agents.last_error.as_deref(),
        Some("TUI context executor is not available")
    );
}

#[test]
fn production_layout_does_not_expose_legacy_nested_inspect_panes() {
    let app = test_app();
    render_app_text_at(&app, 120, 32);
    assert!(app.ops_agents_focused());
}

#[test]
fn mouse_click_context_confirm_and_cancel_regions_match_keyboard_actions() {
    let mut confirm_app = test_app();
    confirm_app
        .mode
        .replace(InteractionMode::ContextSwitchConfirm);
    confirm_app.command_run = Some(CommandRun::new(
        1,
        CommandKind::Build,
        vec!["build".to_string()],
        CommandOptions::default(),
        "sample-app:local".to_string(),
    ));
    confirm_app.context_switcher.pending_action =
        Some(PendingContextSwitchAction::Switch(ContextSwitchRequest {
            global_flags: GolemCliGlobalFlags::default(),
            environment_reference: None,
            server_identity: ServerIdentity::Named("other".to_string()),
            dev_eligible: false,
        }));
    render_app_text_at(&confirm_app, 120, 32);
    let confirm = snapshot_region(&confirm_app, RegionKind::ContextConfirm);

    confirm_app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            confirm.x + 1,
            confirm.y,
        ),
        None,
    );

    assert!(confirm_app.context_switcher.waiting_for_dev_stop);

    let mut cancel_app = test_app();
    cancel_app
        .mode
        .replace(InteractionMode::ContextSwitchConfirm);
    cancel_app.context_switcher.pending_action =
        Some(PendingContextSwitchAction::Switch(ContextSwitchRequest {
            global_flags: GolemCliGlobalFlags::default(),
            environment_reference: None,
            server_identity: ServerIdentity::Named("other".to_string()),
            dev_eligible: false,
        }));
    render_app_text_at(&cancel_app, 120, 32);
    let cancel = snapshot_region(&cancel_app, RegionKind::ContextCancel);

    cancel_app.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            cancel.x + 1,
            cancel.y,
        ),
        None,
    );

    assert_eq!(cancel_app.mode, InteractionMode::ContextPicker);
    assert!(cancel_app.context_switcher.pending_action.is_none());
}

#[test]
fn production_layout_omits_dev_resize_split() {
    let app = test_app();
    render_app_text_at(&app, 120, 32);
    assert!(app.geometry.region(RegionKind::DevPrimarySplit).is_none());
}

#[test]
fn production_layout_exposes_ops_details_resize_split() {
    let mut app = test_app();
    app.ops.agents.detail_visible = true;
    render_app_text_at(&app, 120, 32);
    assert!(app.geometry.region(RegionKind::OpsDetailsSplit).is_some());
}

#[test]
fn deployment_history_navigation_and_responsive_rendering_are_stable() {
    let mut app = test_app();
    app.active_workspace = Workspace::Ops;
    app.ops.select_destination(OpsDestination::Deployments);
    app.ops.deployments.history = (1..=15)
        .rev()
        .map(|revision| crate::tui::ops::deployments::DeploymentRecord {
            revision,
            version: format!("version-{revision}"),
            hash: format!("hash-{revision}"),
        })
        .collect();

    for (width, height) in [(120, 32), (80, 12), (42, 24), (1, 1)] {
        let frame = render_app_text_at(&app, width, height);
        if width > 40 && height > 4 {
            assert!(frame.contains("[ Deployments ]"), "{frame}");
            assert!(frame.contains("Revision"), "{frame}");
        }
    }

    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.ops.deployments.selected, 1);
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.ops.current_route(), &OpsRoute::DeploymentRevision(14));
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.ops.current_route(), &OpsRoute::Root);

    app.handle_key(modified_key(KeyCode::Char('a'), KeyModifiers::CONTROL));
    assert_eq!(app.ops.current_route(), &OpsRoute::DeploymentHistory);
    let frame = render_app_text_at(&app, 100, 24);
    assert!(frame.contains("[ Deployments / History ]"), "{frame}");
}

#[test]
fn bare_repl_key_starts_agent_find_in_ops_first_shell() {
    let mut app = test_app();

    app.handle_key(key(KeyCode::Char('r')));

    assert_eq!(app.active_workspace, Workspace::Ops);
    assert_eq!(app.dev_focus, DevView::Repl);
    assert_eq!(app.mode, InteractionMode::AgentFilter);
    assert_eq!(app.ops.agents.query, "r");
    assert_eq!(app.repl.run.status, ReplStatus::Stopped);

    let frame = render_app_text(&app);
    assert!(!frame.contains("golem repl"), "{frame}");
}

#[test]
fn inactive_repl_output_is_not_rendered_in_ops_shell() {
    let mut app = test_app();
    let (tx, _rx) = test_event_channel();

    app.handle_key(key(KeyCode::Char('r')));
    app.handle_event(
        TuiEvent::NestedCli {
            target: NestedCliTarget::Repl,
            event: NestedCliEvent::Output(b"hello\x1b[2DXY".to_vec()),
        },
        &tx,
    );

    let frame = render_app_text(&app);
    assert!(!frame.contains("helXY"), "{frame}");
}

#[test]
fn inactive_repl_keeps_the_cursor_on_agent_find() {
    let mut app = test_app();
    let (tx, _rx) = test_event_channel();

    app.handle_key(key(KeyCode::Char('r')));
    app.handle_event(
        TuiEvent::NestedCli {
            target: NestedCliTarget::Repl,
            event: NestedCliEvent::Output(b"abc".to_vec()),
        },
        &tx,
    );
    let (_, cursor) = render_app_text_and_cursor(&app);

    assert_eq!(app.mode, InteractionMode::AgentFilter);
    assert_eq!(app.ops.agents.query, "r");
    assert_ne!((cursor.x, cursor.y), (0, 0));
}

#[test]
fn repl_leader_actions_are_not_exposed() {
    let mut app = test_app();

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert_eq!(app.mode, InteractionMode::Leader);

    app.handle_key(key(KeyCode::Char('q')));
    assert_eq!(app.mode, InteractionMode::Normal);
    assert_eq!(app.repl.run.status, ReplStatus::Stopped);

    app.handle_key(modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('k')));
    assert_eq!(app.mode, InteractionMode::Normal);
    assert_eq!(app.repl.run.status, ReplStatus::Stopped);
}

#[test]
fn native_ssh_input_owns_typing_and_renders_its_cursor() {
    let mut app = test_app();
    let agent = AgentIdentity {
        component: "component".to_string(),
        agent_id: "Agent(\"a-long-identifier\")".to_string(),
    };
    app.ops.open_ssh(agent.clone());
    app.ops.ssh.target = Some(agent);
    app.ops.ssh.status = SshStatus::Ready;
    app.mode.replace(InteractionMode::SshInput);

    for character in "echo hello".chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }
    let (frame, cursor) = render_app_text_and_cursor(&app);

    assert_eq!(app.ops.ssh.input, "echo hello");
    assert!(
        frame.contains("Agents / Agent(\"a-long-identifier\") / SSH"),
        "{frame}"
    );
    assert!(frame.contains("echo hello"), "{frame}");
    assert_ne!((cursor.x, cursor.y), (0, 0));

    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.mode, InteractionMode::Normal);
    assert_eq!(app.ops.ssh.input, "echo hello");
}

#[test]
async fn native_ssh_ctrl_c_cancels_the_running_command() {
    let mut app = test_app();
    let (cancel, cancelled) = oneshot::channel();
    app.ops.ssh.status = SshStatus::Running;
    app.ops.ssh.cancel = Some(cancel);
    app.mode.replace(InteractionMode::SshInput);

    app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));

    assert!(cancelled.await.is_ok());
    assert!(app.ops.ssh.cancel.is_none());
    assert_eq!(app.mode, InteractionMode::SshInput);
}

#[test]
fn returning_to_the_same_agent_ssh_preserves_the_session_transcript() {
    let mut app = test_app();
    let agent = AgentIdentity {
        component: "component".to_string(),
        agent_id: "Agent(\"retained\")".to_string(),
    };
    app.ops.open_agent(agent.clone());
    app.ops.ssh.target = Some(agent.clone());
    app.ops.ssh.status = SshStatus::Ready;
    app.ops
        .ssh
        .push(SshLineKind::Stdout, "retained output".to_string());

    app.open_agent_ssh(None);

    assert_eq!(app.ops.current_route(), &OpsRoute::Ssh(agent));
    assert_eq!(app.ops.ssh.status, SshStatus::Ready);
    assert_eq!(app.ops.ssh.lines[0].text, "retained output");
    assert_eq!(app.mode, InteractionMode::SshInput);
}

fn test_app() -> TuiApp {
    let mut ops = OpsWorkspace::default();
    ops.select_destination(OpsDestination::Agents);
    TuiApp {
        should_quit: false,
        active_workspace: Workspace::Ops,
        ops,
        dev_primary: DevView::Repl,
        dev_focus: DevView::Repl,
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
        server: LocalServerService::default(),
        pending_server_restart: None,
        repl: ReplState::default(),
        pending_repl_restart: None,
        agent_actions: None,
        metrics_range_form: None,
        next_command_id: 1,
        selected_target: SelectedTarget {
            context: TuiContextInfo {
                application: "sample-app".to_string(),
                environment: "local".to_string(),
                server: "local".to_string(),
                config_dir: "/tmp/golem-config".to_string(),
                uses_local_server: true,
                dev_eligible: true,
            },
            cli_args: Vec::new(),
            environment_reference: None,
            server_identity: ServerIdentity::Local,
        },
        context_switcher: ContextSwitcherState::new(vec![TuiContextTarget {
            key: "manifest:local".to_string(),
            server_identity: ServerIdentity::Local,
            label: "sample-app/local".to_string(),
            detail: "server: local".to_string(),
            kind: TuiContextTargetKind::ManifestAppContext {
                app: "sample-app".to_string(),
                environment: "local".to_string(),
            },
            global_flags: GolemCliGlobalFlags::default(),
            error: None,
            is_current: true,
        }]),
        context_executor: None,
        auth_prompt: None,
        layout: TuiLayoutState::default(),
        scrollbar_dragging: None,
        geometry: UiGeometry::default(),
        preferences_path: PathBuf::from("/tmp/golem-tui-test-preferences.json"),
        preferences_error: None,
    }
}

async fn test_launch_with_manifest() -> TestLaunchFixture {
    let original_dir =
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    let _ = std::env::set_current_dir(env!("CARGO_MANIFEST_DIR"));
    let app_dir = TempDir::new().expect("app dir");
    let config_dir = TempDir::new().expect("config dir");
    let manifest_path = app_dir.path().join("golem.yaml");
    fs::write(
        &manifest_path,
        format!(
            r#"
manifestVersion: {}
app: picker-app

environments:
  local:
    server: local
  cloud:
    server: cloud
  implicit: {{}}
  custom:
    server:
      url: http://localhost:9881
      workerUrl: http://localhost:9881
      allowInsecure: true
      auth:
        staticToken: token
"#,
            crate::versions::sdk::MANIFEST
        ),
    )
    .expect("write manifest");
    Config::add_profile(
        ProfileName("prod".to_string()),
        Profile {
            custom_url: Some(Url::parse("http://localhost:9882").expect("profile url")),
            custom_worker_url: None,
            allow_insecure: true,
            config: Default::default(),
            auth: AuthenticationConfig::static_builtin_local(),
        },
        false,
        config_dir.path(),
    )
    .expect("write profile");

    let command = GolemCliCommand::parse_from([
        "golem-cli",
        "--config-dir",
        config_dir.path().to_str().expect("config path"),
        "--app-manifest-path",
        manifest_path.to_str().expect("manifest path"),
        "--environment",
        "local",
        "tui",
    ]);
    let context = Arc::new(
        Context::new(command.global_flags.clone(), Some(Output::None))
            .await
            .expect("context"),
    );
    TestLaunchFixture {
        launch: TuiLaunchConfig::new(context, command.global_flags),
        app_dir,
        config_dir,
        original_dir,
    }
}

struct TestLaunchFixture {
    launch: TuiLaunchConfig,
    #[allow(dead_code)]
    app_dir: TempDir,
    #[allow(dead_code)]
    config_dir: TempDir,
    original_dir: PathBuf,
}

impl Drop for TestLaunchFixture {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.original_dir);
    }
}

fn test_current_context_target() -> TuiContextTarget {
    TuiContextTarget {
        key: "manifest:local".to_string(),
        server_identity: ServerIdentity::Local,
        label: "sample-app/local".to_string(),
        detail: "server: local".to_string(),
        kind: TuiContextTargetKind::ManifestAppContext {
            app: "sample-app".to_string(),
            environment: "local".to_string(),
        },
        global_flags: GolemCliGlobalFlags::default(),
        error: None,
        is_current: true,
    }
}

fn test_manifest_context_target(environment: &str) -> TuiContextTarget {
    TuiContextTarget {
        key: format!("manifest:{environment}"),
        server_identity: ServerIdentity::Named("cloud".to_string()),
        label: format!("sample-app/{environment}"),
        detail: "server: cloud".to_string(),
        kind: TuiContextTargetKind::ManifestAppContext {
            app: "sample-app".to_string(),
            environment: environment.to_string(),
        },
        global_flags: GolemCliGlobalFlags::default(),
        error: None,
        is_current: false,
    }
}

fn test_server_context_target(key: &str, label: &str, detail: &str) -> TuiContextTarget {
    TuiContextTarget {
        key: key.to_string(),
        server_identity: ServerIdentity::Named(key.to_string()),
        label: label.to_string(),
        detail: detail.to_string(),
        kind: TuiContextTargetKind::ServerTarget {
            source: TuiServerTargetSource::Profile,
        },
        global_flags: GolemCliGlobalFlags::default(),
        error: None,
        is_current: false,
    }
}

fn test_event_channel() -> (TuiEventSender, mpsc::Receiver<TuiEvent>) {
    let (tx, rx) = mpsc::channel(16);
    (TuiEventSender::single(tx), rx)
}

fn agent_refresh_success(
    context_id: u64,
    response: AgentsMetadataResponseView,
) -> TuiContextTaskResult<AgentRefreshPayload> {
    TuiContextTaskResult::new(
        TuiContextId::new(context_id),
        Ok(AgentRefreshPayload {
            agents: response,
            cursor: None,
            agent_types: None,
        }),
        Vec::new(),
    )
}

fn sample_ops_environment_snapshot(deployment_revision: &str) -> OpsEnvironmentSnapshot {
    OpsEnvironmentSnapshot {
        deployment: Some(OpsDeploymentSnapshot {
            deployment_revision: deployment_revision.to_string(),
            version: format!("demo-{deployment_revision}"),
            hash: format!("hash-{deployment_revision}"),
        }),
    }
}

fn sample_overview_capability(now: i64) -> LocalObservabilityCapability {
    LocalObservabilityCapability {
        status: LocalObservabilityStatus::Ready,
        message: None,
        exporter_name: "golem-agent-otel".to_string(),
        exporter_version: "1.5.7".to_string(),
        sample_interval_seconds: 5,
        retention_days: 7,
        retention_bytes: 512 * 1024 * 1024,
        discarded_points: 0,
        last_service_sample_unix_nanos: Some(now.saturating_sub(2_000_000_000)),
        last_agent_ingest_unix_nanos: Some(now.saturating_sub(4_000_000_000)),
    }
}

fn sample_agents_metadata_response(agents: Vec<AgentMetadataView>) -> AgentsMetadataResponseView {
    AgentsMetadataResponseView {
        agents,
        cursor: None,
    }
}

fn sample_agent_metadata_view(
    component_name: &str,
    agent_name: &str,
    status: golem_common::model::AgentStatus,
) -> AgentMetadataView {
    AgentMetadataView {
        component_name: golem_common::model::component::ComponentName(component_name.to_string()),
        agent_id: golem_common::model::AgentId(uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_OID,
            agent_name.as_bytes(),
        )),
        agent_type: agent_name
            .split_once('(')
            .map(|(name, _)| golem_common::model::agent::AgentTypeName(name.to_string())),
        agent_key: agent_name.contains('(').then(|| agent_name.to_string()),
        origin: if agent_name.contains('(') {
            golem_common::model::agent::AgentOrigin::Keyed
        } else {
            golem_common::model::agent::AgentOrigin::Created
        },
        fingerprint: golem_common::model::AgentFingerprint(uuid::Uuid::nil()),
        created_by: golem_common::model::account::AccountId(uuid::Uuid::nil()),
        environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
        env: BTreeMap::new().into_iter().collect(),
        default_env: BTreeMap::new().into_iter().collect(),
        config: Vec::new(),
        default_config: Vec::new(),
        status,
        underlying_status: None,
        component_revision: golem_common::model::component::ComponentRevision::new(1).unwrap(),
        retry_count: 0,
        pending_invocation_count: 0,
        updates: Vec::new(),
        created_at: "2024-01-01T00:00:00Z".parse().unwrap(),
        last_error: None,
        last_error_kind: None,
        component_size: 0,
        total_linear_memory_size: 0,
        exported_resource_instances: BTreeMap::new().into_iter().collect(),
        source_language: crate::agent_id_display::SourceLanguage::default(),
        secret_config_paths: BTreeSet::new(),
    }
}

fn sample_environment_with_details(
    application_name: &str,
    environment_name: &str,
) -> EnvironmentWithDetails {
    EnvironmentWithDetails {
        environment: golem_common::model::environment::EnvironmentSummary {
            id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
            revision: golem_common::model::environment::EnvironmentRevision::new(1).unwrap(),
            name: golem_common::model::environment::EnvironmentName(environment_name.to_string()),
            diff_model_version: 0,
            compatibility_check: true,
            tool_compatibility_mode: Default::default(),
            version_check: true,
            security_overrides: false,
            current_deployment: None,
        },
        application: golem_common::model::application::ApplicationSummary {
            id: golem_common::model::application::ApplicationId(uuid::Uuid::nil()),
            name: golem_common::model::application::ApplicationName(application_name.to_string()),
        },
        account: golem_common::model::account::AccountSummary {
            id: golem_common::model::account::AccountId(uuid::Uuid::nil()),
            name: "test account".to_string(),
            email: golem_common::model::account::AccountEmail::new("test@example.com".to_string()),
        },
    }
}

fn sample_agents() -> Vec<AgentListItem> {
    vec![
        AgentListItem {
            agent_id: "cart-1".to_string(),
            agent_key: Some("CartAgent(\"cart-1\")".to_string()),
            component: Some("cart".to_string()),
            agent_type: Some("CartAgent".to_string()),
            revision: "1".to_string(),
            pending: "0".to_string(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
            status: AgentStatus::Running,
            last_error_kind: None,
            raw: serde_json::json!({"name":"cart-1"}),
        },
        AgentListItem {
            agent_id: "cart-2".to_string(),
            agent_key: Some("CartAgent(\"cart-2\")".to_string()),
            component: Some("cart".to_string()),
            agent_type: Some("CartAgent".to_string()),
            revision: "1".to_string(),
            pending: "0".to_string(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
            status: AgentStatus::Idle,
            last_error_kind: None,
            raw: serde_json::json!({"name":"cart-2"}),
        },
        AgentListItem {
            agent_id: "order-1".to_string(),
            agent_key: None,
            component: Some("orders".to_string()),
            agent_type: Some("OrderAgent".to_string()),
            revision: "1".to_string(),
            pending: "0".to_string(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
            status: AgentStatus::Running,
            last_error_kind: None,
            raw: serde_json::json!({"name":"order-1"}),
        },
    ]
}

fn sample_oplog_entries(count: usize) -> Vec<oplog::OplogEntry> {
    (0..count)
        .map(|offset| {
            let index = offset as u64 + 1;
            oplog::OplogEntry {
                component: "cart".to_string(),
                agent_id: format!("CartAgent(\"cart-{offset:02}\")"),
                presentation: crate::model::agent::oplog::OplogEntryPresentation {
                    index,
                    timestamp: golem_common::model::Timestamp::from(index),
                    kind: "ImportedFunctionInvoked".to_string(),
                    group: Some(OplogEntryGroupKey::OplogIndex(index)),
                    detail: serde_json::json!({
                        "index": index,
                        "arguments": (0..40).collect::<Vec<_>>(),
                        "result": { "ok": true }
                    }),
                    attribution: None,
                    entry: None,
                    search_text: std::sync::OnceLock::new(),
                },
            }
        })
        .collect()
}

struct TuiTestDriver {
    width: u16,
    height: u16,
}

impl TuiTestDriver {
    fn new(width: u16, height: u16) -> Self {
        Self { width, height }
    }

    fn key(&mut self, app: &mut TuiApp, key: KeyEvent) {
        app.handle_key(key);
    }

    fn frame(&self, app: &TuiApp) -> String {
        render_app_text_at(app, self.width, self.height)
    }

    fn assert_visible(&self, app: &TuiApp, text: &str) {
        let frame = self.frame(app);
        assert!(frame.contains(text), "expected visible `{text}`\n{frame}");
    }
}

fn render_app_text(app: &TuiApp) -> String {
    render_app_text_and_cursor(app).0
}

fn render_app_text_and_cursor(app: &TuiApp) -> (String, ratatui::layout::Position) {
    let backend = TestBackend::new(100, 24);
    let mut terminal = Terminal::new(backend).unwrap();

    terminal.draw(|frame| render(frame, app)).unwrap();

    (
        render_buffer_text(terminal.backend().buffer()),
        terminal.backend().cursor_position(),
    )
}

fn render_app_text_at(app: &TuiApp, width: u16, height: u16) -> String {
    render_buffer_text(&render_app_buffer_at(app, width, height))
}

fn render_app_buffer_at(app: &TuiApp, width: u16, height: u16) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();

    terminal.draw(|frame| render(frame, app)).unwrap();

    terminal.backend().buffer().clone()
}

fn snapshot_region(app: &TuiApp, kind: RegionKind) -> Rect {
    app.geometry
        .region(kind)
        .unwrap_or_else(|| panic!("missing region {kind:?}"))
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::empty(),
    }
}

fn key(code: KeyCode) -> KeyEvent {
    modified_key(code, KeyModifiers::empty())
}

fn modified_key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn sample_metrics_dashboard(panel_count: usize) -> LocalMetricDashboardResponse {
    LocalMetricDashboardResponse {
        source: LocalMetricSource::Agents,
        range: LocalMetricTimeRange {
            from_unix_nanos: 10,
            to_unix_nanos: 20,
        },
        generated_at_unix_nanos: 20,
        freshest_sample_unix_nanos: Some(20),
        stats: vec![LocalMetricDashboardStat {
            id: "invocations".to_string(),
            label: "Invocations started".to_string(),
            value: Some(42.0),
            unit: "1".to_string(),
            approximate: false,
        }],
        panels: (0..panel_count)
            .map(|index| LocalMetricDashboardPanel {
                id: format!("panel-{index}"),
                title: format!("Panel {index}"),
                kind: LocalMetricDashboardPanelKind::TimeSeries,
                series: vec![LocalMetricDashboardSeries {
                    key: format!("series-{index}"),
                    label: format!("Series {index}"),
                    unit: "invocations/s".to_string(),
                    samples: vec![
                        LocalMetricSample {
                            timestamp_unix_nanos: 10,
                            value: index as f64,
                            statistic: "rate".to_string(),
                            source_oplog_index: Some(index as u64),
                        },
                        LocalMetricSample {
                            timestamp_unix_nanos: 20,
                            value: index.saturating_add(1) as f64,
                            statistic: "rate".to_string(),
                            source_oplog_index: Some(index.saturating_add(1) as u64),
                        },
                    ],
                    latest_value: Some(index.saturating_add(1) as f64),
                    approximate: false,
                }],
                empty_reason: None,
                observed_from_unix_nanos: Some(10),
                observed_to_unix_nanos: Some(20),
                approximate: false,
            })
            .collect(),
    }
}

fn render_buffer_text(buffer: &Buffer) -> String {
    let area = buffer.area;
    let mut output = String::new();

    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            if let Some(cell) = buffer.cell((x, y)) {
                output.push_str(cell.symbol());
            }
        }
        output.push('\n');
    }

    output
}
